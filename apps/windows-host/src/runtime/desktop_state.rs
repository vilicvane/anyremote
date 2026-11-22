//! Read-only input-desktop state for an already authorized Windows session.
//!
//! This is a publication/input fence, never a grant to open, capture, switch to,
//! or inject into another desktop. The caller polls Windows authority first.
//! Every returned update invalidates old mappings, including a switch away and
//! back to Default between observations. DefaultActive permits new preparation;
//! it does not revive old frames, input epochs, or audio subscriptions.
use anyhow::{Context, Result, ensure};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};
use windows::Win32::{
    Foundation::{HANDLE, HWND},
    System::{
        RemoteDesktop::ProcessIdToSessionId,
        StationsAndDesktops::{
            CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation,
            GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_NAME,
        },
        Threading::{GetCurrentProcessId, GetCurrentThreadId},
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::{EVENT_SYSTEM_DESKTOPSWITCH, WINEVENT_OUTOFCONTEXT},
    },
};

pub(crate) use anyremote_session::InputDesktopState as State;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) revision: u64,
    pub(crate) state: State,
}

struct Model {
    snapshot: Snapshot,
    reported: u64,
    dirty: bool,
    allowed: Option<bool>,
    exhausted: bool,
}

impl Model {
    fn new() -> Self {
        Self {
            snapshot: Snapshot {
                revision: 1,
                state: State::Unknown,
            },
            reported: 0,
            dirty: true,
            allowed: None,
            exhausted: false,
        }
    }

    fn advance(&mut self, state: State) {
        self.snapshot.state = state;
        match self.snapshot.revision.checked_add(1) {
            Some(revision) => self.snapshot.revision = revision,
            None => {
                self.exhausted = true;
                self.snapshot.state = State::Unknown;
            }
        }
    }

    fn hint(&mut self) {
        // A hint is not a state assertion. Even a coalesced A-B-A transition
        // destroys the old revision before any subsequent native query.
        self.dirty = true;
        self.advance(if self.allowed == Some(false) {
            State::AuthorityUnavailable
        } else {
            State::Unknown
        });
    }

    fn begin(&mut self, allowed: bool, force: bool) -> Result<Option<u64>> {
        ensure!(!self.exhausted, "desktop observation revision exhausted");
        if self.allowed != Some(allowed) {
            self.allowed = Some(allowed);
            self.dirty = true;
        }
        if !self.dirty && !force {
            return Ok(None);
        }
        self.dirty = false;
        Ok(Some(self.snapshot.revision))
    }

    fn complete(&mut self, began: u64, state: State) -> Result<Option<Snapshot>> {
        // Native calls may deliver an out-of-context callback on this thread.
        // Never publish a read spanning another hint. The next poll rechecks.
        if !self.dirty && self.snapshot.revision == began && self.snapshot.state != state {
            self.advance(state);
        }
        ensure!(!self.exhausted, "desktop observation revision exhausted");
        if self.reported == self.snapshot.revision {
            return Ok(None);
        }
        self.reported = self.snapshot.revision;
        Ok(Some(self.snapshot))
    }
}

struct Shared {
    hook: usize,
    model: Model,
}
thread_local! {
    static OBSERVER: RefCell<Weak<RefCell<Shared>>> = const { RefCell::new(Weak::new()) };
}

/// Thread-affine observer. Install on the actor and keep pumping its existing
/// QS_ALLINPUT queue: WinEvent delivery wakes that queue without a polling timer.
/// Rc prevents moving the hook or its destruction to another thread.
pub(crate) struct Observer {
    shared: Rc<RefCell<Shared>>,
    hook: HWINEVENTHOOK,
    session_id: u32,
    #[cfg(test)]
    test_state: Option<State>,
}

impl Observer {
    pub(crate) fn new(session_id: u32) -> Result<Self> {
        ensure!(
            process_session()? == session_id,
            "desktop observer session mismatch"
        );
        ensure!(
            OBSERVER.with(|observer| observer.borrow().upgrade().is_none()),
            "desktop observer already installed on this thread"
        );
        let shared = Rc::new(RefCell::new(Shared {
            hook: 0,
            model: Model::new(),
        }));
        // SAFETY: static out-of-context callback, delivered on this installing
        // thread. No injected code, desktop access, or external UI is requested.
        let hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_DESKTOPSWITCH,
                EVENT_SYSTEM_DESKTOPSWITCH,
                None,
                Some(changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        ensure!(
            !hook.0.is_null(),
            "install desktop observer: {}",
            windows::core::Error::from_thread()
        );
        shared.borrow_mut().hook = hook.0 as usize;
        OBSERVER.with(|observer| *observer.borrow_mut() = Rc::downgrade(&shared));
        Ok(Self {
            shared,
            hook,
            session_id,
            #[cfg(test)]
            test_state: None,
        })
    }

    /// Synthetic actor fixture only; installs no native hook and makes no OS
    /// state assertion. Production construction must use `new`.
    #[cfg(test)]
    pub(crate) fn test_default() -> Self {
        let mut model = Model::new();
        model.snapshot.state = State::DefaultActive;
        model.allowed = Some(true);
        model.dirty = false;
        model.reported = model.snapshot.revision;
        Self {
            shared: Rc::new(RefCell::new(Shared { hook: 0, model })),
            hook: HWINEVENTHOOK::default(),
            session_id: 0,
            test_state: Some(State::DefaultActive),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_set_state(&mut self, state: State) {
        assert!(
            self.test_state.is_some(),
            "not a synthetic desktop observer"
        );
        self.test_state = Some(state);
        self.shared.borrow_mut().model.hint();
    }

    /// Must follow Authority::poll and the actor's message pump. False never
    /// opens the input desktop and overrides any previously readable Default.
    pub(crate) fn poll(&mut self, authority_allowed: bool) -> Result<Option<Snapshot>> {
        self.observe(authority_allowed, false)
    }

    /// Read again at a publication/write boundary; this is still an observation,
    /// not an atomic OS grant. Existing target/input validation remains required.
    pub(crate) fn recheck(&mut self, authority_allowed: bool) -> Result<Option<Snapshot>> {
        self.observe(authority_allowed, true)
    }

    pub(crate) fn current(&self) -> Snapshot {
        self.shared.borrow().model.snapshot
    }

    fn observe(&mut self, allowed: bool, force: bool) -> Result<Option<Snapshot>> {
        let Some(began) = self.shared.borrow_mut().model.begin(allowed, force)? else {
            return Ok(None);
        };
        // Hold no TLS/RefCell borrow across native calls, which can reenter the
        // event callback. No WTS RPC, SendMessage, or target APP code is called.
        let state = if allowed {
            self.read_state()
        } else {
            State::AuthorityUnavailable
        };
        self.shared.borrow_mut().model.complete(began, state)
    }

    fn read_state(&self) -> State {
        #[cfg(test)]
        if let Some(state) = self.test_state {
            return state;
        }
        observe_native(self.session_id).unwrap_or(State::Unknown)
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if self.hook.0.is_null() {
            return;
        }
        // SAFETY: same creating thread and the exact owned hook, removed once.
        unsafe {
            let _ = UnhookWinEvent(self.hook);
        }
        OBSERVER.with(|observer| *observer.borrow_mut() = Weak::new());
    }
}

unsafe extern "system" fn changed(
    hook: HWINEVENTHOOK,
    event: u32,
    _window: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    if event != EVENT_SYSTEM_DESKTOPSWITCH {
        return;
    }
    let shared = OBSERVER.with(|observer| observer.borrow().upgrade());
    if let Some(shared) = shared {
        let mut shared = shared.borrow_mut();
        if shared.hook == hook.0 as usize {
            shared.model.hint();
        }
    }
}

struct Desktop(HDESK);
impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: uniquely owned desktop handle; never installed on a thread.
        unsafe {
            let _ = CloseDesktop(self.0);
        }
    }
}

fn process_session() -> Result<u32> {
    let mut session = 0;
    // SAFETY: read-only query for the caller process with valid output storage.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session)? };
    Ok(session)
}

fn object_name(handle: HANDLE) -> Result<String> {
    // Names are metadata, never arbitrary-sized allocations or window titles.
    let mut text = [0u16; 1024];
    let mut needed = 0;
    // SAFETY: aligned, fixed-size output buffer, valid borrowed desktop/station.
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(text.as_mut_ptr().cast()),
            size_of_val(&text) as u32,
            Some(&mut needed),
        )?
    };
    ensure!(
        needed >= 2 && needed as usize <= size_of_val(&text) && needed % 2 == 0,
        "invalid user-object name length"
    );
    let units = needed as usize / 2;
    ensure!(text[units - 1] == 0, "unterminated user-object name");
    ensure!(
        !text[..units - 1].contains(&0),
        "embedded null in user-object name"
    );
    String::from_utf16(&text[..units - 1]).context("invalid user-object name")
}

fn classify(station: &str, actor: &str, input: &str) -> State {
    if !station.eq_ignore_ascii_case("WinSta0") || !actor.eq_ignore_ascii_case("Default") {
        return State::Unknown;
    }
    if input.eq_ignore_ascii_case("Default") {
        State::DefaultActive
    } else if input.eq_ignore_ascii_case("Winlogon") {
        State::WinlogonDesktop
    } else {
        State::OtherDesktop
    }
}

pub(crate) fn observe_native(expected_session: u32) -> Result<State> {
    ensure!(
        process_session()? == expected_session,
        "desktop observer session changed"
    );
    // SAFETY: borrowed handles for this process/thread, only read their names.
    let (station, actor) = unsafe {
        (
            GetProcessWindowStation()?,
            GetThreadDesktop(GetCurrentThreadId())?,
        )
    };
    let station = object_name(HANDLE(station.0))?;
    let actor = object_name(HANDLE(actor.0))?;
    if !station.eq_ignore_ascii_case("WinSta0") || !actor.eq_ignore_ascii_case("Default") {
        return Ok(State::Unknown);
    }
    // SAFETY: request metadata-read rights only, never switch/hook/control rights.
    let input =
        Desktop(unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)? });
    let input = object_name(HANDLE(input.0.0))?;
    Ok(classify(&station, &actor, &input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::{
            System::StationsAndDesktops::{CreateDesktopW, DESKTOP_CREATEWINDOW},
            UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW},
        },
        core::PCWSTR,
    };

    fn sample(model: &mut Model, allowed: bool, state: State) -> Option<Snapshot> {
        let began = model.begin(allowed, true).unwrap().unwrap();
        model
            .complete(
                began,
                if allowed {
                    state
                } else {
                    State::AuthorityUnavailable
                },
            )
            .unwrap()
    }

    #[test]
    fn only_actual_winlogon_name_in_the_expected_station_is_confirmed() {
        assert_eq!(
            classify("WinSta0", "Default", "Winlogon"),
            State::WinlogonDesktop
        );
        assert_eq!(classify("Service", "Default", "Winlogon"), State::Unknown);
        assert_eq!(classify("WinSta0", "Other", "Default"), State::Unknown);
        assert_eq!(
            classify("WinSta0", "Default", "Private"),
            State::OtherDesktop
        );
        assert_eq!(
            classify("winsta0", "default", "DEFAULT"),
            State::DefaultActive
        );
    }

    #[test]
    fn query_failure_is_unknown_and_restoration_requires_a_new_revision() {
        let mut model = Model::new();
        let original = sample(&mut model, true, State::DefaultActive).unwrap();
        let denied = sample(&mut model, true, State::Unknown).unwrap();
        assert_eq!(denied.state, State::Unknown);
        let restored = sample(&mut model, true, State::DefaultActive).unwrap();
        assert!(original.revision < denied.revision && denied.revision < restored.revision);
        assert_eq!(sample(&mut model, true, State::DefaultActive), None);
    }

    #[test]
    fn a_b_a_switch_hints_cannot_keep_a_default_mapping_alive() {
        let mut model = Model::new();
        let original = sample(&mut model, true, State::DefaultActive).unwrap();
        model.hint();
        model.hint();
        assert_eq!(model.snapshot.state, State::Unknown);
        let restored = sample(&mut model, true, State::DefaultActive).unwrap();
        assert!(restored.revision > original.revision);
        assert_eq!(restored.state, State::DefaultActive);
    }

    #[test]
    fn revocation_overrides_readable_default_and_no_hint_can_reauthorize() {
        let mut model = Model::new();
        sample(&mut model, true, State::DefaultActive).unwrap();
        let revoked = sample(&mut model, false, State::DefaultActive).unwrap();
        assert_eq!(revoked.state, State::AuthorityUnavailable);
        model.hint();
        assert_eq!(model.snapshot.state, State::AuthorityUnavailable);
        assert_eq!(
            sample(&mut model, false, State::WinlogonDesktop)
                .unwrap()
                .state,
            State::AuthorityUnavailable
        );
        assert_eq!(model.begin(false, false).unwrap(), None);
    }

    #[test]
    fn a_hint_during_native_read_fences_that_read_and_requires_another_poll() {
        let mut model = Model::new();
        sample(&mut model, true, State::DefaultActive).unwrap();
        let began = model.begin(true, true).unwrap().unwrap();
        model.hint();
        assert_eq!(
            model
                .complete(began, State::DefaultActive)
                .unwrap()
                .unwrap()
                .state,
            State::Unknown
        );
        assert!(model.dirty);
        assert!(sample(&mut model, true, State::DefaultActive).is_some());
    }

    #[test]
    fn exhausted_revision_is_permanently_unavailable() {
        let mut model = Model::new();
        model.snapshot.revision = u64::MAX;
        model.hint();
        assert_eq!(model.snapshot.state, State::Unknown);
        assert!(model.begin(true, true).is_err());
        assert!(model.complete(u64::MAX, State::DefaultActive).is_err());
    }

    #[test]
    fn synthetic_actor_observer_is_independent_of_native_thread_hooks() {
        let mut observer = Observer::test_default();
        assert_eq!(observer.poll(true).unwrap(), None);
        let original = observer.current();
        observer.test_set_state(State::Unknown);
        assert_eq!(observer.current().state, State::Unknown);
        assert_eq!(observer.poll(true).unwrap().unwrap().state, State::Unknown);
        observer.test_set_state(State::DefaultActive);
        let restored = observer.poll(true).unwrap().unwrap();
        assert_eq!(restored.state, State::DefaultActive);
        assert!(restored.revision > original.revision);
        assert_eq!(
            observer.poll(false).unwrap().unwrap().state,
            State::AuthorityUnavailable
        );
        assert_eq!(observer.recheck(false).unwrap(), None);
    }

    #[test]
    fn actual_hook_lifetime_is_thread_local_and_native_recheck_is_read_only() {
        let session = process_session().unwrap();
        let mut observer = Observer::new(session).unwrap();
        assert!(Observer::new(session).is_err());
        assert_eq!(observer.current().state, State::Unknown);
        assert_eq!(
            observer.poll(false).unwrap().unwrap().state,
            State::AuthorityUnavailable
        );
        assert_eq!(observer.poll(false).unwrap(), None);
        // Pump only the caller thread queue, never broadcast a simulated system
        // desktop event. Actual secure-desktop transitions are not a test action.
        let mut message = MSG::default();
        // SAFETY: dispatch messages actually queued for this test thread.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
        }
        let _ = observer.recheck(true).unwrap();
        assert_ne!(observer.current().state, State::AuthorityUnavailable);
        // Invoke only our own callback to verify the hint path. No OS event is
        // forged and no other observer receives it.
        // SAFETY: the callback only accesses this thread's owned TLS observer.
        unsafe {
            changed(
                observer.hook,
                EVENT_SYSTEM_DESKTOPSWITCH,
                HWND::default(),
                0,
                0,
                0,
                0,
            )
        };
        assert_eq!(observer.current().state, State::Unknown);
        assert!(observer.poll(true).unwrap().is_some());
        drop(observer);
        assert!(Observer::new(session).is_ok());
        assert!(Observer::new(session.wrapping_add(1)).is_err());
    }

    #[test]
    fn own_non_input_desktop_is_other_never_secure_and_is_not_activated() {
        // A fresh named kernel desktop only: never SetThreadDesktop,
        // SwitchDesktop, show/activate windows, or open the secure desktop.
        let name = format!(
            "AnyRemote-DesktopState-{}-{}",
            std::process::id(),
            // SAFETY: read-only caller thread ID.
            unsafe { GetCurrentThreadId() }
        );
        let wide: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: terminated unique name, default security, no device/DEVMODE.
        let own = Desktop(unsafe {
            CreateDesktopW(
                PCWSTR(wide.as_ptr()),
                None,
                None,
                DESKTOP_CONTROL_FLAGS(0),
                DESKTOP_READOBJECTS.0 | DESKTOP_CREATEWINDOW.0,
                None,
            )
            .unwrap()
        });
        let actual = object_name(HANDLE(own.0.0)).unwrap();
        assert_eq!(actual, name);
        assert_eq!(classify("WinSta0", "Default", &actual), State::OtherDesktop);
        // SAFETY: metadata-read only, wrapped in Desktop and closed below. This
        // confirms creation did not select the private object without changing it.
        let input =
            unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) };
        if let Ok(input) = input {
            let input = Desktop(input);
            assert_ne!(object_name(HANDLE(input.0.0)).unwrap(), actual);
        }
    }
}
