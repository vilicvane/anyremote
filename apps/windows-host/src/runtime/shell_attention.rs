//! Optional Shell hints for attention and icon invalidation, not getters of
//! Shell state or proof of changed pixels. Only actor-registered independent
//! roots can leave this desktop's hidden observer.
use super::*;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
    sync::OnceLock,
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
    },
    core::w,
};

const FLASH: usize = 0x8006; // HSHELL_FLASH, distinct from HSHELL_REDRAW.
const REDRAW: usize = 6; // Invalidate the icon; the existing asset path rereads it.
const WAKE: u32 = WM_APP + 1;
const MAX_ROOTS: usize = 4096;
const MAX_CONNECTIONS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RootScope {
    hwnd: usize,
    window_id: u64,
    app: u64,
    owner: usize,
}
impl RootScope {
    fn of(member: &crate::family::Member) -> Self {
        Self {
            hwnd: member.target.hwnd().0 as usize,
            window_id: member.target.id().value(),
            app: member.app_id,
            owner: member.snapshot.owner.map_or(0, |owner| owner.0 as usize),
        }
    }
}
struct RegisteredRoot {
    scope: RootScope,
    revision: u64,
}
struct Entry {
    scope: RootScope,
    revision: u64,
    flash: Option<u64>,
    redraw: Option<u64>,
    deferred: Option<(u64, u64)>,
}
struct Known {
    app: u64,
    sequence: u64,
}
#[derive(Default)]
struct Model {
    epoch: u64,
    observation: u64,
    sequence: u64,
    suspended: bool,
    roots: HashMap<usize, Entry>,
    // The sequence when each connection first received this directory identity.
    // Late subscribers cannot acquire a notification that preceded their grant.
    known: HashMap<u64, HashMap<u64, Known>>,
}
impl Model {
    fn replace(&mut self, epoch: u64, observation: u64, roots: Vec<RegisteredRoot>) -> Result<()> {
        let mut old = std::mem::take(&mut self.roots);
        ensure!(
            roots.len() <= MAX_ROOTS,
            "Shell attention root limit exceeded"
        );
        let mut next = HashMap::new();
        for RegisteredRoot { scope, revision } in roots {
            ensure!(
                scope.hwnd != 0 && scope.window_id != 0 && scope.app != 0,
                "invalid Shell attention identity"
            );
            let previous = old
                .remove(&scope.hwnd)
                .filter(|p| self.epoch == epoch && p.scope == scope);
            // Flash belongs to an input snapshot. An icon reread belongs to
            // the root's lifetime: a title/icon change may itself advance its
            // input revision before the Shell hint is drained.
            let flash = previous
                .as_ref()
                .filter(|p| p.revision == revision)
                .and_then(|p| p.flash);
            let redraw = previous.as_ref().and_then(|p| p.redraw);
            let deferred = previous.and_then(|p| p.deferred);
            ensure!(
                next.insert(
                    scope.hwnd,
                    Entry {
                        scope,
                        revision,
                        flash,
                        redraw,
                        deferred,
                    }
                )
                .is_none(),
                "duplicate Shell attention HWND"
            );
        }
        self.epoch = epoch;
        self.observation = observation;
        self.roots = next;
        self.suspended = false;
        Ok(())
    }
    fn receive(&mut self, kind: usize, hwnd: usize) -> bool {
        if self.suspended && kind == FLASH {
            return false;
        }
        let Some(entry) = self.roots.get_mut(&hwnd) else {
            return false;
        };
        let field = match kind {
            FLASH => &mut entry.flash,
            REDRAW => &mut entry.redraw,
            _ => return false,
        };
        let Some(sequence) = self.sequence.checked_add(1) else {
            self.roots.clear();
            return false;
        };
        self.sequence = sequence;
        *field = Some(sequence);
        true
    }
    fn delivered(&mut self, connection: u64, event: &ServerEvent) {
        if !self.known.contains_key(&connection) && self.known.len() >= MAX_CONNECTIONS {
            return;
        }
        match event {
            ServerEvent::Windows { windows, .. } => {
                let old = self.known.remove(&connection).unwrap_or_default();
                let next = windows
                    .iter()
                    .filter(|w| w.role == WindowRole::Independent)
                    .take(MAX_ROOTS)
                    .map(|w| {
                        (
                            w.window_id,
                            Known {
                                app: w.app_id,
                                sequence: old
                                    .get(&w.window_id)
                                    .filter(|known| known.app == w.app_id)
                                    .map_or(self.sequence, |known| known.sequence),
                            },
                        )
                    })
                    .collect();
                self.known.insert(connection, next);
            }
            ServerEvent::WindowOpened { window } | ServerEvent::WindowChanged { window, .. } => {
                let known = self.known.entry(connection).or_default();
                if window.role == WindowRole::Independent
                    && (known.contains_key(&window.window_id) || known.len() < MAX_ROOTS)
                {
                    let entry = known.entry(window.window_id).or_insert(Known {
                        app: window.app_id,
                        sequence: self.sequence,
                    });
                    if entry.app != window.app_id {
                        *entry = Known {
                            app: window.app_id,
                            sequence: self.sequence,
                        };
                    }
                } else if window.role != WindowRole::Independent {
                    known.remove(&window.window_id);
                }
            }
            ServerEvent::WindowClosed { window_id } => {
                if let Some(known) = self.known.get_mut(&connection) {
                    known.remove(window_id);
                }
            }
            _ => {}
        }
    }
    fn pending(&mut self) -> Vec<RootHint> {
        if self.suspended {
            return Vec::new();
        }
        self.roots
            .values_mut()
            .filter_map(|root| {
                let has_recipient = |sequence: u64| {
                    self.known.values().any(|known| {
                        known.get(&root.scope.window_id).is_some_and(|known| {
                            known.app == root.scope.app && known.sequence < sequence
                        })
                    })
                };
                let flash = root.flash.filter(|sequence| has_recipient(*sequence));
                // Deferred work waits for a sealed catalog observation, without
                // rescanning subscriber maps on unrelated actor/media wakes.
                let ready_redraw = root
                    .redraw
                    .filter(|sequence| root.deferred != Some((*sequence, self.observation)));
                let redraw = ready_redraw.filter(|sequence| has_recipient(*sequence));
                root.flash = flash;
                if ready_redraw.is_some() && redraw.is_none() {
                    // A later subscriber cannot acquire this old hint. There
                    // is no reason to keep checking an empty recipient set.
                    root.redraw = None;
                    root.deferred = None;
                }
                (flash.is_some() || redraw.is_some()).then_some(RootHint {
                    scope: root.scope,
                    revision: root.revision,
                    epoch: self.epoch,
                    observation: self.observation,
                    sequence: self.sequence,
                    flash,
                    redraw,
                })
            })
            .collect()
    }

    fn matching(&mut self, hint: &RootHint) -> Option<&mut Entry> {
        if self.epoch != hint.epoch {
            return None;
        }
        self.roots
            .get_mut(&hint.scope.hwnd)
            .filter(|root| root.scope == hint.scope)
    }

    fn defer(&mut self, hint: &RootHint) {
        if let Some(root) = self.matching(hint) {
            // Even a reentrant FLASH was received under the uncertain
            // observation. Only icon invalidations can survive uncertainty.
            root.flash = None;
            if let Some(sequence) = hint.redraw.filter(|s| root.redraw == Some(*s)) {
                // Retain the original sequence: a subscriber arriving during
                // recovery must not acquire a notification preceding its grant.
                // Only a new REDRAW or successful catalog revision permits a
                // retry; unrelated actor/media wakes do not query this root.
                root.deferred = Some((sequence, hint.observation));
            }
        }
    }

    fn discard(&mut self, hint: &RootHint) {
        if let Some(root) = self.matching(hint) {
            root.flash = None;
            if root
                .redraw
                .is_some_and(|sequence| sequence <= hint.sequence)
            {
                root.redraw = None;
                root.deferred = None;
            }
        }
    }

    fn complete(&mut self, hint: &RootHint, input_revision: u64) -> Vec<Hint> {
        let Some(root) = self.matching(hint) else {
            return Vec::new();
        };
        let flash = hint.flash.filter(|s| root.flash == Some(*s));
        let redraw = hint.redraw.filter(|s| root.redraw == Some(*s));
        // A successful FLASH read must not consume a gated icon. Nor may an
        // old completion clear a genuinely newer reentrant Shell hint.
        if flash.is_some() {
            root.flash = None;
        }
        if redraw.is_some() {
            root.redraw = None;
            root.deferred = None;
        }
        let mut hints = Vec::new();
        for (kind, sequence) in [
            (
                HintKind::Attention,
                flash.filter(|_| input_revision == hint.revision),
            ),
            (HintKind::Icon, redraw),
        ] {
            let Some(sequence) = sequence else { continue };
            for (&connection, known) in &self.known {
                if known
                    .get(&hint.scope.window_id)
                    .is_some_and(|known| known.app == hint.scope.app && known.sequence < sequence)
                {
                    hints.push(Hint {
                        kind,
                        connection,
                        window_id: hint.scope.window_id,
                        epoch: hint.epoch,
                    });
                }
            }
        }
        hints
    }

    fn suspend(&mut self) {
        if self.suspended {
            return;
        }
        self.suspended = true;
        for root in self.roots.values_mut() {
            root.flash = None;
        }
    }
}
struct Shared {
    hwnd: usize,
    message: u32,
    wake_posted: bool,
    model: Model,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HintKind {
    Attention,
    Icon,
}
struct Hint {
    kind: HintKind,
    connection: u64,
    window_id: u64,
    epoch: u64,
}
struct RootHint {
    scope: RootScope,
    revision: u64,
    epoch: u64,
    observation: u64,
    sequence: u64,
    flash: Option<u64>,
    redraw: Option<u64>,
}
thread_local! {static OBSERVER:RefCell<Weak<RefCell<Shared>>>=const{RefCell::new(Weak::new())};}

pub(super) struct Observer {
    shared: Rc<RefCell<Shared>>,
    hwnd: HWND,
}
impl Observer {
    /// Same actor thread/desktop, no ShowWindow, activation, process hook or input.
    pub(super) fn new() -> Result<Self> {
        ensure!(
            OBSERVER.with(|s| s.borrow().upgrade().is_none()),
            "Shell attention observer already installed"
        );
        static CLASS: OnceLock<std::result::Result<(), String>> = OnceLock::new();
        let registered = CLASS.get_or_init(|| {
            // SAFETY: own process module and static callback/class name.
            unsafe {
                let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
                let class = WNDCLASSW {
                    lpfnWndProc: Some(procedure),
                    hInstance: HINSTANCE(instance.0),
                    lpszClassName: w!("AnyRemote.ShellAttention.v1"),
                    ..Default::default()
                };
                if RegisterClassW(&class) == 0 {
                    return Err(windows::core::Error::from_thread().to_string());
                }
                Ok(())
            }
        });
        if let Err(error) = registered {
            anyhow::bail!("Shell attention class: {error}")
        }
        // SAFETY: dynamic message identifier has no pointers or side effects on APPs.
        let message = unsafe { RegisterWindowMessageW(w!("SHELLHOOK")) };
        ensure!(message != 0, "register Shell attention message failed");
        let shared = Rc::new(RefCell::new(Shared {
            hwnd: 0,
            message,
            wake_posted: false,
            model: Model::default(),
        }));
        OBSERVER.with(|s| *s.borrow_mut() = Rc::downgrade(&shared));
        // SAFETY: hidden non-activating own HWND on the actor desktop; no user data pointer.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("AnyRemote.ShellAttention.v1"),
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(HINSTANCE(GetModuleHandleW(None)?.0)),
                None,
            )
        }?;
        shared.borrow_mut().hwnd = hwnd.0 as usize;
        let observer = Self { shared, hwnd };
        // Failure leaves no registration; Drop closes the exact owned HWND.
        ensure!(
            // SAFETY: this observer retains the exact own live HWND on its UI thread.
            unsafe { RegisterShellHookWindow(hwnd) }.as_bool(),
            "register Shell attention observer failed"
        );
        Ok(observer)
    }
    pub(super) fn delivered(&mut self, connection: u64, event: &ServerEvent) {
        self.shared.borrow_mut().model.delivered(connection, event);
    }
    pub(super) fn disconnect(&mut self, connection: u64) {
        self.shared.borrow_mut().model.known.remove(&connection);
    }
    fn clear(&mut self) {
        self.shared.borrow_mut().model.roots.clear();
    }
}
impl Drop for Observer {
    fn drop(&mut self) {
        self.clear();
        // SAFETY: same-thread exact HWND; Rc prevents transfer of this owner.
        unsafe {
            let _ = DeregisterShellHookWindow(self.hwnd);
            let _ = DestroyWindow(self.hwnd);
        }
        OBSERVER.with(|s| *s.borrow_mut() = Weak::new());
    }
}
unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let shared = OBSERVER.with(|s| s.borrow().upgrade());
    if let Some(shared) = shared {
        let mut shared = shared.borrow_mut();
        if shared.hwnd == hwnd.0 as usize && message == WAKE {
            shared.wake_posted = false;
            return LRESULT(0);
        }
        if shared.hwnd == hwnd.0 as usize && message == shared.message {
            // All other Shell messages are ignored; in particular no LPARAM
            // pointer (e.g. HSHELL_GETMINRECT) is dereferenced. Fixed-bit-like
            // coalescing uses the already allocated authorized-root table.
            if shared.model.receive(wparam.0, lparam.0 as usize) && !shared.wake_posted {
                // A sent Shell message may be dispatched reentrantly during
                // any native actor call, after this turn's hint drain. Keep
                // one queued wake so accepted work cannot sleep indefinitely.
                // Deferred snapshot failures never manufacture another wake.
                // SAFETY: exact own observer HWND, scalar private message.
                shared.wake_posted =
                    unsafe { PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0)) }.is_ok();
            }
            return LRESULT(0);
        }
    }
    // SAFETY: forward unhandled messages to the system default procedure.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

impl Runtime {
    pub(super) fn clear_attention(&mut self) {
        if let Some(observer) = &mut self.attention {
            observer.clear();
        }
    }
    pub(super) fn suspend_attention(&mut self) {
        if !self.ordinary_desktop_ready() || self.catalog_fault.is_some() {
            self.clear_attention();
        } else if let Some(observer) = &mut self.attention {
            observer.shared.borrow_mut().model.suspend();
        }
    }
    pub(super) fn refresh_attention(&mut self) {
        let desktop = self.input_desktop.current();
        if !self.ordinary_desktop_ready() || self.catalog_fault.is_some() {
            self.clear_attention();
            return;
        }
        if self.observation_recovery.is_some() {
            self.suspend_attention();
            return;
        }
        let members = self.catalog.members.values().filter(|m| {
            m.role == WindowRole::Independent && (m.snapshot.visible || m.snapshot.minimized)
        });
        let mut roots = Vec::new();
        for member in members {
            match member.target.validate() {
                Ok(()) => roots.push(RegisteredRoot {
                    scope: RootScope::of(member),
                    revision: member.snapshot.input_revision,
                }),
                // The lifetime marker/process has ended. Removing this root
                // must not discard an unrelated authorized root's dirty icon.
                Err(anyremote_windows_control::Error::StaleTarget) => {}
                Err(anyremote_windows_control::Error::StateChanged) => {
                    self.suspend_attention();
                    return;
                }
                Err(error) => {
                    // Closed/ObservationLost here describe the shared tracker,
                    // not merely a dead member. No root is safe to publish.
                    self.clear_attention();
                    crate::diagnostic!("Shell attention roots: {error:#}");
                    return;
                }
            }
        }
        let Some(observer) = &mut self.attention else {
            return;
        };
        let result =
            observer
                .shared
                .borrow_mut()
                .model
                .replace(desktop.revision, self.observed, roots);
        if let Err(error) = result {
            observer.clear();
            crate::diagnostic!("Shell attention roots: {error:#}");
        }
    }
    pub(super) fn announce_attention(&mut self) {
        self.announce_attention_with(TrackedWindow::snapshot);
    }

    fn announce_attention_with(
        &mut self,
        mut snapshot: impl FnMut(
            &TrackedWindow,
        ) -> std::result::Result<
            WindowSnapshot,
            anyremote_windows_control::Error,
        >,
    ) {
        if !self.ordinary_desktop_ready() || self.catalog_fault.is_some() {
            self.clear_attention();
            return;
        }
        if self.observation_recovery.is_some() {
            self.suspend_attention();
            return;
        }
        let Some(observer) = &self.attention else {
            return;
        };
        let shared = observer.shared.clone();
        let pending = shared.borrow_mut().model.pending();
        for hint in pending {
            let desktop = self.input_desktop.current();
            if !self.ordinary_desktop_ready() || desktop.revision != hint.epoch {
                shared.borrow_mut().model.discard(&hint);
                continue;
            }
            let Some(member) = self.catalog.members.get(&hint.scope.window_id).filter(|m| {
                RootScope::of(m) == hint.scope
                    && m.role == WindowRole::Independent
                    && (m.snapshot.visible || m.snapshot.minimized)
            }) else {
                shared.borrow_mut().model.discard(&hint);
                continue;
            };
            // Strong native snapshot validates the original process/window marker;
            // read once per hinted root, then share that observation across all
            // existing subscribers. Never consume a transiently unreadable icon.
            let current = match snapshot(&member.target) {
                Ok(current) => current,
                Err(anyremote_windows_control::Error::StateChanged) => {
                    shared.borrow_mut().model.defer(&hint);
                    continue;
                }
                Err(_) => {
                    shared.borrow_mut().model.discard(&hint);
                    continue;
                }
            };
            // An icon can change without a new directory entry or input revision.
            // A newly hidden or re-owned root must first be reconciled instead.
            if (!current.visible && !current.minimized)
                || current.owner.map_or(0, |owner| owner.0 as usize) != hint.scope.owner
                || self.input_desktop.current().revision != hint.epoch
                || !self.ordinary_desktop_ready()
            {
                shared.borrow_mut().model.discard(&hint);
                continue;
            }
            let deliveries = shared
                .borrow_mut()
                .model
                .complete(&hint, current.input_revision);
            for delivery in deliveries {
                if delivery.epoch != self.input_desktop.current().revision
                    || !self.clients.contains_key(&delivery.connection)
                {
                    continue;
                }
                self.control_event(
                    delivery.connection,
                    match delivery.kind {
                        HintKind::Attention => ServerEvent::WindowAttention {
                            window_id: delivery.window_id,
                        },
                        HintKind::Icon => ServerEvent::WindowAssetChanged {
                            window_id: delivery.window_id,
                            kind: anyremote_session::WindowAssetKind::Icon,
                        },
                    },
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "shell_attention_tests.rs"]
mod tests;
