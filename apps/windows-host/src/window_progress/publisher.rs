//! Optional source-side cooperation. Own all taskbar calls for this window;
//! using ITaskbarList3 elsewhere invalidates the completeness of this snapshot.
use super::*;
use anyhow::Context;
use std::{cell::Cell, marker::PhantomData, rc::Rc};
use windows::Win32::{
    Foundation::{HWND, LRESULT},
    System::{Com::*, Threading::GetCurrentProcessId},
    UI::{Accessibility::NotifyWinEvent, Shell::*},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Model {
    state: Option<State>,
    value: Option<Value>,
}

impl Model {
    fn state(&mut self, state: State) {
        self.state = Some(state);
        if matches!(state, State::NoProgress | State::Indeterminate) {
            self.value = None;
        }
    }

    fn value(&mut self, value: Value) {
        self.value = Some(value);
        if matches!(
            self.state,
            Some(State::NoProgress | State::Indeterminate | State::Normal)
        ) {
            self.state = Some(State::Normal);
        }
        // A late value alone cannot rule out an existing Paused/Error state.
    }
}

/// Use on the source HWND's creating thread after COM initialization. The
/// native Shell interface and its snapshot never move to the host worker.
pub(crate) struct Publisher {
    hwnd: HWND,
    thread: u32,
    taskbar: ITaskbarList3,
    query: u32,
    button_created: u32,
    shell_created: u32,
    revision: Cell<u32>,
    model: Cell<Model>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl Publisher {
    pub(crate) fn new(hwnd: HWND) -> Result<Self> {
        let mut pid = 0;
        // SAFETY: read native ownership before retaining this source HWND.
        let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        // SAFETY: only compares the caller's own process/thread identities.
        let (current_thread, current_pid) =
            unsafe { (GetCurrentThreadId(), GetCurrentProcessId()) };
        ensure!(
            thread == current_thread && pid == current_pid,
            "taskbar publisher must own this process's source UI window"
        );
        // SAFETY: caller initialized COM; the source creates its own Shell API.
        let taskbar: ITaskbarList3 =
            unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)? };
        // SAFETY: initializing this newly created Shell interface.
        unsafe { taskbar.HrInit()? };
        // SAFETY: these standard notification names are process-independent.
        let (button_created, shell_created) = unsafe {
            (
                RegisterWindowMessageW(w!("TaskbarButtonCreated")),
                RegisterWindowMessageW(w!("TaskbarCreated")),
            )
        };
        ensure!(
            button_created != 0 && shell_created != 0,
            "register Shell lifecycle messages"
        );
        Ok(Self {
            hwnd,
            thread,
            taskbar,
            query: query_message()?,
            button_created,
            shell_created,
            revision: Cell::new(2),
            model: Cell::new(Model::default()),
            _thread_bound: PhantomData,
        })
    }

    fn begin(&self) -> Result<u32> {
        // SAFETY: comparing the current thread, without switching its queue.
        let current_thread = unsafe { GetCurrentThreadId() };
        ensure!(
            current_thread == self.thread,
            "taskbar publisher thread changed"
        );
        let revision = self.revision.get();
        ensure!(
            revision != 0 && revision & 1 == 0,
            "taskbar publication reentered or exhausted"
        );
        let next = revision
            .checked_add(2)
            .context("taskbar publication sequence exhausted")?;
        self.revision.set(next - 1);
        Ok(next)
    }

    fn finish(&self, revision: u32, model: Model, succeeded: bool) -> Result<()> {
        ensure!(
            self.revision.get() == revision - 1,
            "source taskbar lifecycle changed during publication"
        );
        self.model.set(model);
        self.revision.set(revision);
        if succeeded && model.state.is_some() {
            self.notify();
        }
        Ok(())
    }

    fn notify(&self) {
        // SAFETY: invalidation of this source's own cooperative snapshot only.
        // No foreign window receives input. Observers must reread, not interpret
        // the event itself as a progress state or proof of Shell presentation.
        unsafe {
            NotifyWinEvent(
                EVENT_OBJECT_VALUECHANGE,
                self.hwnd,
                OBJID_WINDOW.0,
                CHILDID_SELF as i32,
            )
        };
    }

    pub(crate) fn set_state(&self, state: State) -> Result<()> {
        let next = self.begin()?;
        // SAFETY: source owns this HWND; the state is one supported native flag.
        let result = unsafe {
            self.taskbar
                .SetProgressState(self.hwnd, TBPFLAG(state.flag() as i32))
        };
        let mut model = self.model.get();
        if result.is_ok() {
            model.state(state);
        }
        self.finish(next, model, result.is_ok())?;
        result.map_err(Into::into)
    }

    pub(crate) fn set_value(&self, completed: u64, total: u64) -> Result<()> {
        let next = self.begin()?;
        // SAFETY: original u64 arguments are forwarded only to this own HWND.
        let result = unsafe { self.taskbar.SetProgressValue(self.hwnd, completed, total) };
        let mut model = self.model.get();
        if result.is_ok() {
            model.value(Value { completed, total });
        }
        self.finish(next, model, result.is_ok())?;
        result.map_err(Into::into)
    }

    pub(crate) fn snapshot(&self) -> Option<Snapshot> {
        let revision = self.revision.get();
        let model = self.model.get();
        (revision != 0 && revision & 1 == 0)
            .then_some(model.state)
            .flatten()
            .map(|state| Snapshot {
                state,
                value: model.value,
            })
    }

    /// Call from the source WndProc before its ordinary dispatch. A Shell
    /// restart loses publication history; it does not authorize guessing or
    /// automatically reissuing old progress. The APP can explicitly republish.
    pub(crate) fn message(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        if message == WM_NCDESTROY {
            self.model.set(Model::default());
            self.revision.set(0);
            return None;
        }
        if message == self.button_created || message == self.shell_created {
            self.model.set(Model::default());
            let revision = self.revision.get();
            self.revision.set(if revision == 0 {
                0
            } else {
                (revision | 1).checked_add(1).unwrap_or(0)
            });
            self.notify();
            return None;
        }
        if message != self.query || lparam.0 != MAGIC as isize {
            return None;
        }
        let model = self.model.get();
        let word = match wparam.0 {
            0 => MAGIC,
            1 => self.revision.get(),
            2 => model.state.map_or(UNAVAILABLE, State::flag),
            3 => u32::from(model.value.is_some()),
            4 => model.value.map_or(0, |value| value.completed as u32),
            5 => model
                .value
                .map_or(0, |value| (value.completed >> 32) as u32),
            6 => model.value.map_or(0, |value| value.total as u32),
            7 => model.value.map_or(0, |value| (value.total >> 32) as u32),
            _ => UNAVAILABLE,
        };
        Some(LRESULT(word as i32 as isize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_values_preserve_unknown_state_and_blocking_states() {
        let mut model = Model::default();
        model.value(Value {
            completed: 37,
            total: 100,
        });
        assert_eq!(model.state, None);
        model.state(State::Paused);
        model.value(Value {
            completed: 45,
            total: 100,
        });
        assert_eq!(model.state, Some(State::Paused));
        model.state(State::Error);
        model.value(Value {
            completed: 100,
            total: 100,
        });
        assert_eq!(model.state, Some(State::Error));
        model.state(State::NoProgress);
        assert_eq!(model.value, None);
    }

    #[test]
    fn busy_to_blocking_has_no_invented_generic_fraction() {
        let mut model = Model::default();
        model.state(State::Normal);
        model.value(Value {
            completed: 75,
            total: 100,
        });
        model.state(State::Indeterminate);
        assert_eq!(model.value, None);
        model.state(State::Error);
        assert_eq!(model.value, None);
        model.state(State::Indeterminate);
        model.value(Value {
            completed: u64::MAX - 1,
            total: u64::MAX,
        });
        assert_eq!(model.state, Some(State::Normal));
        assert_eq!(
            model.value,
            Some(Value {
                completed: u64::MAX - 1,
                total: u64::MAX
            })
        );
    }
}
