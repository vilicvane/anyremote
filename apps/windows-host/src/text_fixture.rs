//! VM-only native text oracle. It observes its own controls and TSF context;
//! neither text operations nor their acknowledgements come from the host bridge.
#[path = "../../windows-lab/computer.rs"]
mod computer;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    io::{self, BufRead, Write},
    mem::size_of,
    rc::Rc,
    sync::mpsc,
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            COLOR_WINDOW, ClientToScreen, CreateFontIndirectW, DeleteObject, GetMonitorInfoW,
            GetObjectW, HBRUSH, HFONT, HGDIOBJ, LOGFONTW, MONITOR_DEFAULTTONULL, MONITORINFOEXW,
            MonitorFromWindow,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
            LibraryLoader::{GetModuleHandleW, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
            Threading::GetCurrentThreadId,
        },
        UI::{
            Controls::{EM_GETSEL, EM_SETSEL},
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow},
            Input::KeyboardAndMouse::{GetFocus, SetFocus},
            Shell::{DefSubclassProc, SetWindowSubclass},
            TextServices::*,
            WindowsAndMessaging::*,
        },
    },
    core::{Interface, PCWSTR, Ref, implement, w},
};

const COMMAND: u32 = WM_APP + 74;
const PUBLISH: u32 = WM_APP + 75;
const RICH: usize = 1401;
const EDIT: usize = 1402;
const BUTTON: usize = 1403;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Control {
    Rich,
    Edit,
    Button,
}

#[derive(Deserialize)]
struct Request {
    id: u64,
    #[serde(flatten)]
    command: Command,
}
#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Command {
    State,
    Focus {
        target: Control,
    },
    Seed {
        target: Control,
        text: String,
        selection: [u32; 2],
    },
    ReadOnly {
        target: Control,
        enabled: bool,
    },
    Password {
        target: Control,
        enabled: bool,
    },
    Resize {
        size: [u32; 2],
    },
    Move {
        origin: [i32; 2],
    },
    /// Explicit opt-in, only on this VM fixture. Decimal strings preserve the
    /// complete native u64 API arguments in JSON command senders.
    TaskbarProgress {
        state: crate::window_progress::State,
        value: Option<ProgressValue>,
    },
    Close,
}

#[derive(Deserialize)]
struct ProgressValue {
    completed: String,
    total: String,
}

#[derive(Default)]
struct Notices {
    hwnd: Cell<HWND>,
    pending: Cell<bool>,
    edit_events: Cell<u64>,
    layout_events: Cell<u64>,
    focus_events: Cell<u64>,
}
impl Notices {
    fn changed(&self) {
        let hwnd = self.hwnd.get();
        if !hwnd.0.is_null() && !self.pending.replace(true) {
            // SAFETY: this is the fixture-owned notification window, with no pointers in the message.
            if unsafe { PostMessageW(Some(hwnd), PUBLISH, WPARAM(0), LPARAM(0)) }.is_err() {
                self.pending.set(false);
            }
        }
    }
}

#[implement(ITfThreadMgrEventSink)]
struct ManagerSink(Rc<Notices>);
impl ITfThreadMgrEventSink_Impl for ManagerSink_Impl {
    fn OnInitDocumentMgr(&self, _: Ref<ITfDocumentMgr>) -> windows::core::Result<()> {
        self.0.changed();
        Ok(())
    }
    fn OnUninitDocumentMgr(&self, _: Ref<ITfDocumentMgr>) -> windows::core::Result<()> {
        self.0.changed();
        Ok(())
    }
    fn OnSetFocus(
        &self,
        _: Ref<ITfDocumentMgr>,
        _: Ref<ITfDocumentMgr>,
    ) -> windows::core::Result<()> {
        self.0.focus_events.set(self.0.focus_events.get() + 1);
        self.0.changed();
        Ok(())
    }
    fn OnPushContext(&self, _: Ref<ITfContext>) -> windows::core::Result<()> {
        self.0.changed();
        Ok(())
    }
    fn OnPopContext(&self, _: Ref<ITfContext>) -> windows::core::Result<()> {
        self.0.changed();
        Ok(())
    }
}

#[implement(ITfTextEditSink, ITfTextLayoutSink)]
struct ContextSink(Rc<Notices>);
impl ITfTextEditSink_Impl for ContextSink_Impl {
    fn OnEndEdit(
        &self,
        _: Ref<ITfContext>,
        _: u32,
        _: Ref<ITfEditRecord>,
    ) -> windows::core::Result<()> {
        self.0.edit_events.set(self.0.edit_events.get() + 1);
        self.0.changed();
        Ok(())
    }
}
impl ITfTextLayoutSink_Impl for ContextSink_Impl {
    fn OnLayoutChange(
        &self,
        _: Ref<ITfContext>,
        _: TfLayoutCode,
        _: Ref<ITfContextView>,
    ) -> windows::core::Result<()> {
        self.0.layout_events.set(self.0.layout_events.get() + 1);
        self.0.changed();
        Ok(())
    }
}

struct Subscription {
    source: ITfSource,
    cookie: u32,
}
impl Drop for Subscription {
    fn drop(&mut self) {
        // SAFETY: this subscription was created on and is destroyed on the fixture UI thread.
        let _ = unsafe { self.source.UnadviseSink(self.cookie) };
    }
}
struct Observer {
    manager: ITfThreadMgr,
    profiles: ITfInputProcessorProfileMgr,
    manager_sink: Option<Subscription>,
    contexts: Vec<ObservedContext>,
    notices: Rc<Notices>,
}
struct ObservedContext {
    context: ITfContext,
    _sinks: Vec<Subscription>,
}
impl Observer {
    fn new(notices: Rc<Notices>) -> Result<Self> {
        // SAFETY: COM is initialized as STA for the entire fixture lifetime.
        let manager: ITfThreadMgr =
            unsafe { CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER) }?;
        // SAFETY: this independent profile observer is created and queried on the fixture STA.
        let profiles = unsafe {
            CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
        }?;
        // SAFETY: balanced by Observer::drop on this thread.
        unsafe { manager.Activate() }?;
        let mut observer = Self {
            manager,
            profiles,
            manager_sink: None,
            contexts: Vec::new(),
            notices,
        };
        let source: ITfSource = observer.manager.cast()?;
        let sink: ITfThreadMgrEventSink = ManagerSink(observer.notices.clone()).into();
        // SAFETY: the COM source retains this valid sink until its cookie is unadvised.
        let cookie = unsafe { source.AdviseSink(&ITfThreadMgrEventSink::IID, &sink) }?;
        observer.manager_sink = Some(Subscription { source, cookie });
        Ok(observer)
    }
    fn snapshot(&mut self) -> Result<Value> {
        // The nullable COM getters return S_OK plus null when focus is absent;
        // use their raw ABI instead of converting an absent context into E_POINTER.
        // SAFETY: each out pointer is valid optional COM storage on this observer's STA.
        let context = unsafe {
            let mut document: Option<ITfDocumentMgr> = None;
            (self.manager.vtable().GetFocus)(
                self.manager.as_raw(),
                (&mut document as *mut Option<ITfDocumentMgr>).cast(),
            )
            .ok()?;
            let mut context: Option<ITfContext> = None;
            if let Some(document) = document {
                (document.vtable().GetTop)(
                    document.as_raw(),
                    (&mut context as *mut Option<ITfContext>).cast(),
                )
                .ok()?;
            }
            context
        };
        if let Some(context) = &context
            && !self
                .contexts
                .iter()
                .any(|observed| observed.context == *context)
        {
            ensure!(
                self.contexts.len() < 64,
                "fixture TSF context bound exceeded"
            );
            let source: ITfSource = context.cast()?;
            let sink: ITfTextEditSink = ContextSink(self.notices.clone()).into();
            let mut sinks = Vec::new();
            for iid in [&ITfTextEditSink::IID, &ITfTextLayoutSink::IID] {
                // SAFETY: both interfaces are implemented by the same retained sink.
                let cookie = unsafe { source.AdviseSink(iid, &sink) }?;
                sinks.push(Subscription {
                    source: source.clone(),
                    cookie,
                });
            }
            self.contexts.push(ObservedContext {
                context: context.clone(),
                _sinks: sinks,
            });
        }
        let mut count = 0;
        // Keep observing old contexts after focus leaves them: a button with no
        // text context must not make an outstanding RichEdit composition vanish
        // from the independent oracle. All controls live until fixture shutdown.
        for observed in &self.contexts {
            let composition: ITfContextComposition = observed.context.cast()?;
            // SAFETY: enumerate real TSF composition views without editing the document.
            let enumerator = unsafe { composition.EnumCompositions() }?;
            loop {
                let mut items = [None];
                let mut fetched = 0;
                // SAFETY: one-element output slice and fetched counter live for the call.
                unsafe { enumerator.Next(&mut items, &mut fetched) }?;
                if fetched == 0 {
                    break;
                }
                count += 1;
                ensure!(
                    count <= 16,
                    "fixture composition enumeration exceeded bound"
                );
            }
        }
        let mut profile = TF_INPUTPROCESSORPROFILE::default();
        // SAFETY: this only reads the fixture thread's active keyboard profile into valid storage.
        let status = unsafe {
            (self.profiles.vtable().GetActiveProfile)(
                self.profiles.as_raw(),
                &GUID_TFCAT_TIP_KEYBOARD,
                &mut profile,
            )
        };
        let profile = if status.0 == 0 {
            json!({"type":profile.dwProfileType,"language":profile.langid,
                "clsid":format!("{:?}",profile.clsid),"profile":format!("{:?}",profile.guidProfile),
                "keyboard_layout":profile.hkl.0 as usize})
        } else {
            json!({"hresult":status.0})
        };
        Ok(
            json!({"present":context.is_some(),"observed_contexts":self.contexts.len(),
            "compositions":count,"profile":profile}),
        )
    }
}
impl Drop for Observer {
    fn drop(&mut self) {
        self.contexts.clear();
        self.manager_sink.take();
        // SAFETY: balances this observer's Activate on its UI thread.
        let _ = unsafe { self.manager.Deactivate() };
    }
}

struct Fixture {
    root: Cell<HWND>,
    rich: Cell<HWND>,
    edit: Cell<HWND>,
    button: Cell<HWND>,
    notices: Rc<Notices>,
    observer: RefCell<Option<Observer>>,
    progress: RefCell<Option<crate::window_progress::Publisher>>,
    revision: Cell<u64>,
    native_changes: Cell<u64>,
    ime_messages: Cell<u64>,
    dpi_changes: Cell<u64>,
    font: Cell<HFONT>,
    f23_down: Cell<u64>,
    f23_up: Cell<u64>,
    f23_held: Cell<bool>,
    previous_compositions: Cell<usize>,
    composition_transitions: Cell<u64>,
    ready: Cell<bool>,
}
impl Fixture {
    fn update_font(&self) -> Result<()> {
        let root = self.root.get();
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        // SAFETY: each child borrows the font until the next synchronous WM_SETFONT
        // or destruction. The fixture owns all three controls on this thread.
        unsafe {
            windows::Win32::UI::HiDpi::SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS.0,
                metrics.cbSize,
                Some((&mut metrics as *mut NONCLIENTMETRICSW).cast()),
                0,
                GetDpiForWindow(root),
            )?;
            let font = CreateFontIndirectW(&metrics.lfMessageFont);
            ensure!(!font.0.is_null(), "create DPI-scaled fixture font");
            for hwnd in [self.rich.get(), self.edit.get(), self.button.get()] {
                if !hwnd.0.is_null() {
                    SendMessageW(
                        hwnd,
                        WM_SETFONT,
                        Some(WPARAM(font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }
            let previous = self.font.replace(font);
            if !previous.0.is_null() {
                let _ = DeleteObject(previous.into());
            }
        }
        Ok(())
    }
    fn control(&self, target: Control) -> HWND {
        match target {
            Control::Rich => self.rich.get(),
            Control::Edit => self.edit.get(),
            Control::Button => self.button.get(),
        }
    }
    fn snapshot(&self) -> Result<Value> {
        let tsf = self
            .observer
            .borrow_mut()
            .as_mut()
            .context("fixture TSF observer missing")?
            .snapshot()?;
        let count = tsf["compositions"].as_u64().unwrap_or(0) as usize;
        if self.previous_compositions.replace(count) != count {
            self.composition_transitions
                .set(self.composition_transitions.get() + 1);
        }
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: reads only this fixture UI thread's native input state.
        unsafe { GetGUIThreadInfo(GetCurrentThreadId(), &mut gui) }?;
        let caret = if gui.hwndCaret.0.is_null() {
            None
        } else {
            let mut top = POINT {
                x: gui.rcCaret.left,
                y: gui.rcCaret.top,
            };
            let mut bottom = POINT {
                x: gui.rcCaret.right,
                y: gui.rcCaret.bottom,
            };
            ensure!(
                // SAFETY: these coordinates belong to the reported fixture caret HWND.
                unsafe {
                    ClientToScreen(gui.hwndCaret, &mut top).as_bool()
                        && ClientToScreen(gui.hwndCaret, &mut bottom).as_bool()
                },
                "map fixture caret"
            );
            Some([top.x, top.y, bottom.x, bottom.y])
        };
        let mut client = RECT::default();
        let mut bounds = RECT::default();
        let mut monitor = MONITORINFOEXW::default();
        monitor.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: observe only this fixture's own root and its current output.
        let (dpi, focus, foreground) = unsafe {
            GetClientRect(self.root.get(), &mut client)?;
            GetWindowRect(self.root.get(), &mut bounds)?;
            GetMonitorInfoW(
                MonitorFromWindow(self.root.get(), MONITOR_DEFAULTTONULL),
                &mut monitor.monitorInfo,
            )
            .ok()?;
            (
                GetDpiForWindow(self.root.get()),
                GetFocus(),
                GetForegroundWindow(),
            )
        };
        let progress = self
            .progress
            .borrow()
            .as_ref()
            .and_then(|publisher| publisher.snapshot())
            .map(|snapshot| {
                json!({"state":snapshot.state,"value":snapshot.value.map(|value|
                json!({"completed":value.completed.to_string(),"total":value.total.to_string()}))})
            });
        Ok(json!({
            "pid":std::process::id(),"hwnd":self.root.get().0 as usize,"dpi":dpi,
            "window_rect":[bounds.left,bounds.top,bounds.right,bounds.bottom],
            "monitor":String::from_utf16_lossy(monitor.szDevice.split(|ch| *ch == 0).next().unwrap_or_default()),
            "dpi_changes":self.dpi_changes.get(),"client_size":[client.right,client.bottom],
            "focus_hwnd":focus.0 as usize,"foreground_hwnd":foreground.0 as usize,
            "rich":control_snapshot(self.rich.get())?,"edit":control_snapshot(self.edit.get())?,
            "button_hwnd":self.button.get().0 as usize,"caret":caret,"tsf":tsf,
            "native_changes":self.native_changes.get(),"ime_messages":self.ime_messages.get(),
            "f23":{"down":self.f23_down.get(),"up":self.f23_up.get(),"held":self.f23_held.get()},
            "tsf_edit_events":self.notices.edit_events.get(),"tsf_layout_events":self.notices.layout_events.get(),
            "tsf_focus_events":self.notices.focus_events.get(),"composition_transitions":self.composition_transitions.get(),
            "taskbar_progress":progress
        }))
    }
    fn publish(&self) -> Result<()> {
        if !self.ready.get() {
            return Ok(());
        }
        self.revision.set(self.revision.get() + 1);
        emit(
            json!({"event":"text_fixture_state","revision":self.revision.get(),"state":self.snapshot()?}),
        )
    }
    fn layout(&self) -> Result<()> {
        let root = self.root.get();
        if root.0.is_null() {
            return Ok(());
        }
        let mut rect = RECT::default();
        // SAFETY: all rectangles and child HWNDs are owned by the current UI thread.
        unsafe {
            GetClientRect(root, &mut rect)?;
            let dpi = GetDpiForWindow(root) as i32;
            let gap = (12 * dpi / 96).max(8);
            let button = (36 * dpi / 96).max(28);
            let width = (rect.right - 2 * gap).max(40);
            let height = ((rect.bottom - 4 * gap - button) / 2).max(30);
            for (hwnd, y, h) in [
                (self.rich.get(), gap, height),
                (self.edit.get(), 2 * gap + height, height),
                (self.button.get(), 3 * gap + 2 * height, button),
            ] {
                if !hwnd.0.is_null() {
                    SetWindowPos(hwnd, None, gap, y, width, h, SWP_NOZORDER | SWP_NOACTIVATE)?;
                }
            }
        }
        Ok(())
    }
    fn command(&self, command: Command) -> Result<bool> {
        match command {
            Command::State => {}
            Command::Focus { target } => {
                let control = self.control(target);
                // SAFETY: focus changes are confined to this fixture's own controls.
                unsafe {
                    let _ = SetForegroundWindow(self.root.get());
                    let _ = SetFocus(Some(control));
                }
                ensure!(
                    // SAFETY: read actual native focus instead of assuming activation succeeded.
                    unsafe { GetFocus() == control && GetForegroundWindow() == self.root.get() },
                    "fixture foreground/focus denied"
                );
            }
            Command::Seed {
                target,
                text,
                selection,
            } => {
                ensure!(
                    !matches!(target, Control::Button),
                    "button is not a text field"
                );
                let mut utf16: Vec<_> = text.encode_utf16().collect();
                ensure!(
                    utf16.len() <= 4096 && !utf16.contains(&0),
                    "invalid fixture text"
                );
                ensure!(
                    selection[0] <= selection[1] && selection[1] as usize <= utf16.len(),
                    "invalid fixture selection"
                );
                utf16.push(0);
                // SAFETY: bounded NUL-terminated text is sent synchronously to an owned control.
                unsafe {
                    SetWindowTextW(self.control(target), PCWSTR(utf16.as_ptr()))?;
                    SendMessageW(
                        self.control(target),
                        EM_SETSEL,
                        Some(WPARAM(selection[0] as usize)),
                        Some(LPARAM(selection[1] as isize)),
                    );
                }
            }
            Command::ReadOnly { target, enabled } => {
                ensure!(
                    !matches!(target, Control::Button),
                    "button is not a text field"
                );
                // SAFETY: EM_SETREADONLY changes only this fixture control.
                unsafe {
                    SendMessageW(
                        self.control(target),
                        0x00CF,
                        Some(WPARAM(enabled as usize)),
                        Some(LPARAM(0)),
                    );
                }
            }
            Command::Password { target, enabled } => {
                ensure!(
                    !matches!(target, Control::Button),
                    "button is not a text field"
                );
                // SAFETY: EM_SETPASSWORDCHAR changes only this fixture control.
                unsafe {
                    SendMessageW(
                        self.control(target),
                        0x00CC,
                        Some(WPARAM(if enabled { 42 } else { 0 })),
                        Some(LPARAM(0)),
                    );
                }
            }
            Command::Resize { size } => {
                ensure!(
                    size.iter().all(|value| (320..=4096).contains(value)),
                    "fixture size out of bounds"
                );
                let mut bounds = RECT {
                    right: size[0] as i32,
                    bottom: size[1] as i32,
                    ..Default::default()
                };
                // SAFETY: convert desired physical client bounds and resize only the owned window.
                unsafe {
                    AdjustWindowRectExForDpi(
                        &mut bounds,
                        WS_OVERLAPPEDWINDOW,
                        false,
                        WINDOW_EX_STYLE::default(),
                        GetDpiForWindow(self.root.get()),
                    )?;
                    SetWindowPos(
                        self.root.get(),
                        None,
                        0,
                        0,
                        bounds.right - bounds.left,
                        bounds.bottom - bounds.top,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    )?;
                }
            }
            Command::Move { origin } => {
                // SAFETY: moving this fixture changes no other application window.
                unsafe {
                    SetWindowPos(
                        self.root.get(),
                        None,
                        origin[0],
                        origin[1],
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                }?;
            }
            Command::TaskbarProgress { state, value } => {
                let value = value
                    .map(|value| -> Result<crate::window_progress::Value> {
                        Ok(crate::window_progress::Value {
                            completed: value.completed.parse().context("invalid completed u64")?,
                            total: value.total.parse().context("invalid total u64")?,
                        })
                    })
                    .transpose()?;
                ensure!(
                    value.is_none()
                        || !matches!(
                            state,
                            crate::window_progress::State::NoProgress
                                | crate::window_progress::State::Indeterminate
                        ),
                    "NoProgress/Indeterminate cannot carry a determinate value"
                );
                if self.progress.borrow().is_none() {
                    // Initialization stays on the fixture STA; ordinary text
                    // cases never opt into Shell progress or native publications.
                    let publisher = crate::window_progress::Publisher::new(self.root.get())?;
                    self.progress.borrow_mut().replace(publisher);
                }
                let progress = self.progress.borrow();
                let publisher = progress.as_ref().expect("initialized publisher");
                publisher.set_state(state)?;
                if let Some(value) = value {
                    publisher.set_value(value.completed, value.total)?;
                }
            }
            Command::Close => return Ok(false),
        }
        self.notices.changed();
        Ok(true)
    }
}

fn control_snapshot(hwnd: HWND) -> Result<Value> {
    // SAFETY: bounded reads of a native control owned by this same UI thread.
    unsafe {
        let mut text = vec![0_u16; 8193];
        let length = GetWindowTextW(hwnd, &mut text).max(0) as usize;
        ensure!(length < 8192, "fixture oracle text exceeds bound");
        text.truncate(length);
        let (mut start, mut end) = (0_u32, 0_u32);
        SendMessageW(
            hwnd,
            EM_GETSEL,
            Some(WPARAM((&mut start as *mut u32) as usize)),
            Some(LPARAM((&mut end as *mut u32) as isize)),
        );
        let mut bounds = RECT::default();
        GetWindowRect(hwnd, &mut bounds)?;
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let font = SendMessageW(hwnd, WM_GETFONT, None, None);
        let mut actual = LOGFONTW::default();
        let bytes = size_of::<LOGFONTW>() as i32;
        let font_height = (font.0 != 0
            && GetObjectW(
                HGDIOBJ(font.0 as *mut _),
                bytes,
                Some((&mut actual as *mut LOGFONTW).cast()),
            ) == bytes)
            .then_some(actual.lfHeight);
        Ok(
            // WM_CHAR may expose a transient high surrogate before its matching
            // low surrogate. Preserve exact units; only the display is lossy.
            json!({"hwnd":hwnd.0 as usize,"text":String::from_utf16_lossy(&text),"utf16":text,
            "selection":[start,end],"rect":[bounds.left,bounds.top,bounds.right,bounds.bottom],"font_height":font_height,
            "read_only":style & ES_READONLY as u32 != 0,"password":style & ES_PASSWORD as u32 != 0}),
        )
    }
}

fn emit(value: Value) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &value)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

unsafe extern "system" fn control_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: subclass reference points to the fixture Box retained until after all child windows are destroyed.
    let fixture = unsafe { &*(data as *const Fixture) };
    // SAFETY: forward the unchanged message to the actual native control before observing it.
    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    if wparam.0 == 134 && matches!(message, WM_KEYDOWN | WM_KEYUP) {
        let down = message == WM_KEYDOWN;
        let count = if down {
            &fixture.f23_down
        } else {
            &fixture.f23_up
        };
        count.set(count.get() + 1);
        fixture.f23_held.set(down);
        fixture.notices.changed();
    }
    if matches!(
        message,
        WM_IME_STARTCOMPOSITION | WM_IME_COMPOSITION | WM_IME_ENDCOMPOSITION
    ) {
        fixture.ime_messages.set(fixture.ime_messages.get() + 1);
    }
    if matches!(
        message,
        WM_SETFOCUS
            | WM_KILLFOCUS
            | WM_IME_STARTCOMPOSITION
            | WM_IME_COMPOSITION
            | WM_IME_ENDCOMPOSITION
            | WM_KEYUP
            | WM_LBUTTONUP
    ) {
        fixture.notices.changed();
    }
    result
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        // SAFETY: WM_NCCREATE supplies the CreateWindowExW parameter while its Box remains alive.
        unsafe {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            (*(create.lpCreateParams as *const Fixture)).root.set(hwnd);
        }
    }
    // SAFETY: this slot is initialized only by the WM_NCCREATE branch above.
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const Fixture;
    if !state.is_null() {
        // SAFETY: fixture storage outlives this window and all message dispatch.
        let fixture = unsafe { &*state };
        if let Some(publisher) = fixture.progress.borrow().as_ref()
            && let Some(reply) = publisher.message(message, wparam, lparam)
        {
            return reply;
        }
        let result = match message {
            PUBLISH => {
                fixture.notices.pending.set(false);
                fixture.publish()
            }
            WM_COMMAND => {
                if (wparam.0 >> 16) as u32 == EN_CHANGE {
                    fixture.native_changes.set(fixture.native_changes.get() + 1);
                }
                fixture.notices.changed();
                Ok(())
            }
            WM_SIZE | WM_MOVE => {
                fixture.notices.changed();
                fixture.layout()
            }
            WM_DPICHANGED if lparam.0 != 0 => {
                fixture.dpi_changes.set(fixture.dpi_changes.get() + 1);
                // SAFETY: Windows provides a valid proposed RECT for this message.
                let rect = unsafe { &*(lparam.0 as *const RECT) };
                // SAFETY: applies the proposed bounds only to the fixture's own window.
                let result = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                };
                fixture.notices.changed();
                result
                    .map_err(anyhow::Error::from)
                    .and_then(|()| fixture.update_font())
            }
            WM_CLOSE => {
                // SAFETY: this window belongs to the current UI thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                return LRESULT(0);
            }
            WM_DESTROY => {
                fixture.ready.set(false);
                fixture.notices.hwnd.set(HWND::default());
                // SAFETY: exits only this fixture's native message loop.
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            _ => {
                // SAFETY: forwards the original message for this live window.
                return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
            }
        };
        if let Err(error) = result {
            eprintln!("text fixture observation: {error:#}");
        }
        return LRESULT(0);
    }
    // SAFETY: retain default handling before fixture state is attached.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful STA initialization in run.
        unsafe { CoUninitialize() };
    }
}

struct OwnedWindow<'a>(&'a Fixture);
impl Drop for OwnedWindow<'_> {
    fn drop(&mut self) {
        self.0.ready.set(false);
        self.0.notices.hwnd.set(HWND::default());
        self.0.observer.borrow_mut().take();
        // SAFETY: the fixture storage still lives, including after partial child creation.
        unsafe {
            let root = self.0.root.get();
            if !root.0.is_null() && IsWindow(Some(root)).as_bool() {
                let _ = DestroyWindow(root);
            }
            let font = self.0.font.take();
            if !font.0.is_null() {
                let _ = DeleteObject(font.into());
            }
        }
    }
}

pub(crate) fn run() -> Result<()> {
    computer::require_text_lab(&["ANYREMOTE-VIEW2", "ANYREMOTE-UI2", "ANYREMOTE-ID4"])?;
    // SAFETY: this standalone entry owns COM initialization on its UI thread.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() }?;
    let _apartment = Apartment;
    let _pixels = crate::native::PhysicalPixels::new()?;
    let notices = Rc::new(Notices::default());
    let fixture = Box::new(Fixture {
        root: Cell::default(),
        rich: Cell::default(),
        edit: Cell::default(),
        button: Cell::default(),
        notices: notices.clone(),
        observer: RefCell::new(Some(Observer::new(notices.clone())?)),
        progress: RefCell::new(None),
        revision: Cell::new(0),
        native_changes: Cell::new(0),
        ime_messages: Cell::new(0),
        dpi_changes: Cell::new(0),
        font: Cell::default(),
        f23_down: Cell::new(0),
        f23_up: Cell::new(0),
        f23_held: Cell::new(false),
        previous_compositions: Cell::new(0),
        composition_transitions: Cell::new(0),
        ready: Cell::new(false),
    });
    let _window = OwnedWindow(&fixture);
    // SAFETY: all Win32 resources are created and dispatched on this fixture thread.
    let thread = unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = w!("AnyRemote.TextFixture");
        let definition = WNDCLASSW {
            hInstance: instance,
            lpszClassName: class,
            lpfnWndProc: Some(procedure),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
            ..Default::default()
        };
        ensure!(
            RegisterClassW(&definition) != 0,
            "register text fixture class"
        );
        let root = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("AnyRemote native TSF text fixture"),
            WS_OVERLAPPEDWINDOW,
            120,
            100,
            900,
            720,
            None,
            None,
            Some(instance),
            Some((&*fixture as *const Fixture).cast()),
        )?;
        notices.hwnd.set(root);
        LoadLibraryExW(w!("Msftedit.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        for (id, class, label) in [
            (RICH, w!("RICHEDIT50W"), w!("")),
            (EDIT, w!("EDIT"), w!("")),
            (BUTTON, w!("BUTTON"), w!("Move focus here")),
        ] {
            let style = WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | if id == BUTTON {
                    WINDOW_STYLE(BS_PUSHBUTTON as u32)
                } else if id == RICH {
                    WS_VSCROLL
                        | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32)
                } else {
                    WINDOW_STYLE(ES_AUTOHSCROLL as u32)
                };
            let control = CreateWindowExW(
                WS_EX_CLIENTEDGE,
                class,
                label,
                style,
                0,
                0,
                10,
                10,
                Some(root),
                Some(HMENU(id as *mut _)),
                Some(instance),
                None,
            )?;
            match id {
                RICH => fixture.rich.set(control),
                EDIT => fixture.edit.set(control),
                _ => fixture.button.set(control),
            }
            if id == RICH {
                // Explicit native TSF integration and EN_CHANGE notifications.
                SendMessageW(control, 1228, Some(WPARAM(0x10000)), Some(LPARAM(0x10000)));
                SendMessageW(control, WM_USER + 69, Some(WPARAM(0)), Some(LPARAM(1)));
            }
            ensure!(
                SetWindowSubclass(
                    control,
                    Some(control_proc),
                    1,
                    &*fixture as *const Fixture as usize
                )
                .as_bool(),
                "observe native fixture control"
            );
        }
        fixture.update_font()?;
        fixture.layout()?;
        fixture.ready.set(true);
        let _ = ShowWindow(root, SW_SHOWNORMAL);
        GetCurrentThreadId()
    };
    emit(
        json!({"event":"text_fixture_ready","pid":std::process::id(),"hwnd":fixture.root.get().0 as usize,
            "rich_hwnd":fixture.rich.get().0 as usize,"edit_hwnd":fixture.edit.get().0 as usize,"button_hwnd":fixture.button.get().0 as usize}),
    )?;
    let (sender, receiver) = mpsc::sync_channel(16);
    std::thread::Builder::new()
        .name("text-fixture-commands".into())
        .spawn(move || {
            let input = io::stdin();
            for line in input.lock().lines() {
                let request = line.map_err(anyhow::Error::from).and_then(|line| {
                    ensure!(line.len() <= 64 * 1024, "fixture command too large");
                    Ok(serde_json::from_str::<Request>(&line)?)
                });
                if sender.send(request).is_err() {
                    return;
                }
                crate::native::wake_thread(thread, COMMAND);
            }
            crate::native::wake_thread(thread, WM_QUIT);
        })?;
    loop {
        let mut message = MSG::default();
        // SAFETY: native message pump for this fixture UI thread.
        let status = unsafe { GetMessageW(&mut message, None, 0, 0) }.0;
        ensure!(status >= 0, "text fixture GetMessage failed");
        if status == 0 {
            break;
        }
        if message.message == COMMAND {
            while let Ok(request) = receiver.try_recv() {
                let request = request?;
                let result = fixture.command(request.command);
                match result {
                    Ok(running) => {
                        emit(
                            json!({"event":"text_fixture_reply","id":request.id,"ok":true,"state":fixture.snapshot()?}),
                        )?;
                        if !running {
                            return Ok(());
                        }
                    }
                    Err(error) => emit(
                        json!({"event":"text_fixture_reply","id":request.id,"ok":false,"error":format!("{error:#}")}),
                    )?,
                }
            }
        } else {
            // SAFETY: ordinary dialog focus navigation and control text processing on this thread.
            unsafe {
                if !IsDialogMessageW(fixture.root.get(), &message).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
    }
    Ok(())
}
