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
const MAX_ROOTS: usize = 4096;
const MAX_CONNECTIONS: usize = 32;

struct Entry {
    id: u64,
    revision: u64,
    flash: Option<u64>,
    redraw: Option<u64>,
}
#[derive(Default)]
struct Model {
    epoch: u64,
    sequence: u64,
    roots: HashMap<usize, Entry>,
    // The sequence when each connection first received this directory identity.
    // Late subscribers cannot acquire a notification that preceded their grant.
    known: HashMap<u64, HashMap<u64, u64>>,
}
impl Model {
    fn replace(&mut self, epoch: u64, roots: Vec<(usize, u64, u64)>) -> Result<()> {
        let mut old = std::mem::take(&mut self.roots);
        ensure!(
            roots.len() <= MAX_ROOTS,
            "Shell attention root limit exceeded"
        );
        let mut next = HashMap::new();
        for (hwnd, id, revision) in roots {
            ensure!(hwnd != 0 && id != 0, "invalid Shell attention identity");
            let previous = old
                .remove(&hwnd)
                .filter(|p| self.epoch == epoch && p.id == id);
            // Flash belongs to an input snapshot. An icon reread belongs to
            // the root's lifetime: a title/icon change may itself advance its
            // input revision before the Shell hint is drained.
            let flash = previous
                .as_ref()
                .filter(|p| p.revision == revision)
                .and_then(|p| p.flash);
            let redraw = previous.and_then(|p| p.redraw);
            ensure!(
                next.insert(
                    hwnd,
                    Entry {
                        id,
                        revision,
                        flash,
                        redraw
                    }
                )
                .is_none(),
                "duplicate Shell attention HWND"
            );
        }
        self.epoch = epoch;
        self.roots = next;
        Ok(())
    }
    fn receive(&mut self, kind: usize, hwnd: usize) {
        let Some(entry) = self.roots.get_mut(&hwnd) else {
            return;
        };
        let field = match kind {
            FLASH => &mut entry.flash,
            REDRAW => &mut entry.redraw,
            _ => return,
        };
        let Some(sequence) = self.sequence.checked_add(1) else {
            self.roots.clear();
            return;
        };
        self.sequence = sequence;
        *field = Some(sequence);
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
                            *old.get(&w.window_id).unwrap_or(&self.sequence),
                        )
                    })
                    .collect();
                self.known.insert(connection, next);
            }
            ServerEvent::WindowOpened { window } | ServerEvent::WindowChanged { window } => {
                let known = self.known.entry(connection).or_default();
                if window.role == WindowRole::Independent && known.len() < MAX_ROOTS {
                    known.entry(window.window_id).or_insert(self.sequence);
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
    fn drain(&mut self) -> Vec<Hint> {
        let mut hints = Vec::new();
        for root in self.roots.values_mut() {
            for (kind, sequence) in [
                (HintKind::Attention, root.flash.take()),
                (HintKind::Icon, root.redraw.take()),
            ] {
                let Some(sequence) = sequence else { continue };
                for (&connection, known) in &self.known {
                    if known.get(&root.id).is_some_and(|seen| *seen < sequence) {
                        hints.push(Hint {
                            kind,
                            connection,
                            window_id: root.id,
                            revision: root.revision,
                            epoch: self.epoch,
                        });
                    }
                }
            }
        }
        hints
    }
}
struct Shared {
    hwnd: usize,
    message: u32,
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
    revision: u64,
    epoch: u64,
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
        if shared.hwnd == hwnd.0 as usize && message == shared.message {
            // All other Shell messages are ignored; in particular no LPARAM
            // pointer (e.g. HSHELL_GETMINRECT) is dereferenced. Fixed-bit-like
            // coalescing uses the already allocated authorized-root table.
            shared.model.receive(wparam.0, lparam.0 as usize);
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
    pub(super) fn refresh_attention(&mut self) {
        let desktop = self.input_desktop.current();
        if !self.ordinary_desktop_ready()
            || self.catalog_fault.is_some()
            || self.observation_recovery.is_some()
        {
            self.clear_attention();
            return;
        }
        let roots = self.catalog.members.values().filter(|m| {
            m.role == WindowRole::Independent && (m.snapshot.visible || m.snapshot.minimized)
        });
        let roots = roots
            .map(|m| {
                m.target.validate()?;
                Ok((
                    m.target.hwnd().0 as usize,
                    m.target.id().value(),
                    m.snapshot.input_revision,
                ))
            })
            .collect::<Result<Vec<_>>>();
        let Some(observer) = &mut self.attention else {
            return;
        };
        let result = roots.and_then(|roots| {
            observer
                .shared
                .borrow_mut()
                .model
                .replace(desktop.revision, roots)
        });
        if let Err(error) = result {
            observer.clear();
            crate::diagnostic!("Shell attention roots: {error:#}");
        }
    }
    pub(super) fn announce_attention(&mut self) {
        let Some(observer) = &mut self.attention else {
            return;
        };
        let hints = observer.shared.borrow_mut().model.drain();
        for hint in hints {
            let desktop = self.input_desktop.current();
            if !self.ordinary_desktop_ready()
                || desktop.revision != hint.epoch
                || self.catalog_fault.is_some()
                || self.observation_recovery.is_some()
                || !self.clients.contains_key(&hint.connection)
            {
                continue;
            }
            let Some(member) = self.catalog.members.get(&hint.window_id).filter(|m| {
                m.role == WindowRole::Independent && (m.snapshot.visible || m.snapshot.minimized)
            }) else {
                continue;
            };
            // Strong native snapshot validates the original process/window marker;
            // an event is a hint, never a fresh window or input authorization.
            let Ok(current) = member.target.snapshot() else {
                continue;
            };
            // An icon can change without a new directory entry or input revision.
            // A newly hidden or re-owned root must first be reconciled instead.
            if (!current.visible && !current.minimized)
                || current.owner != member.snapshot.owner
                || (hint.kind == HintKind::Attention && current.input_revision != hint.revision)
                || member.target.id().value() != hint.window_id
                || self.input_desktop.current().revision != hint.epoch
                || !self.ordinary_desktop_ready()
            {
                continue;
            }
            self.control_event(
                hint.connection,
                match hint.kind {
                    HintKind::Attention => ServerEvent::WindowAttention {
                        window_id: hint.window_id,
                    },
                    HintKind::Icon => ServerEvent::WindowAssetChanged {
                        window_id: hint.window_id,
                        kind: anyremote_session::WindowAssetKind::Icon,
                    },
                },
            );
        }
    }
}

#[cfg(test)]
#[path = "shell_attention_tests.rs"]
mod tests;
