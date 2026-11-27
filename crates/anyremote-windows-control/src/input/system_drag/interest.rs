//! Optional, read-only provider interest, never input authorization.
//!
//! UIA requires event registration/removal on one non-window MTA thread. One
//! lazy process worker serves a latest-only slot across trackers. A blocked
//! provider can delay this optional capability, but cannot block an actor or
//! cause replacement trackers to accumulate worker threads. Empty callbacks
//! carry no state, so even callbacks after removal have no observable effect.

use crate::{Error, TrackedWindow};
use std::sync::{
    Arc, Condvar, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use windows::{
    Win32::{
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Accessibility::*,
    },
    core::{Ref, implement},
};

const EVENTS: [UIA_EVENT_ID; 6] = [
    UIA_Drag_DragStartEventId,
    UIA_Drag_DragCancelEventId,
    UIA_Drag_DragCompleteEventId,
    UIA_DropTarget_DragEnterEventId,
    UIA_DropTarget_DragLeaveEventId,
    UIA_DropTarget_DroppedEventId,
];

#[derive(Default)]
pub(crate) struct Registry {
    owner: Arc<Owner>,
}

impl Registry {
    /// Queue interest in this already-authorized strong root. Success means
    /// queued, not that UIA has finished subscribing or granted any input.
    pub(crate) fn select(&self, root: TrackedWindow) -> Result<Lease, Error> {
        root.validate()?;
        service()?.select(&self.owner, root)
    }

    /// Synchronously forget this tracker's desired root, without waiting for
    /// any COM call. The worker also discards an in-flight obsolete result.
    pub(crate) fn close(&self) {
        self.owner.closed.store(true, Ordering::Release);
        let slot = service_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(slot) = slot {
            slot.clear_owner(&self.owner);
        }
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.close();
    }
}

pub(crate) type Lease = Ticket<TrackedWindow>;

#[derive(Default)]
struct Owner {
    closed: AtomicBool,
}

// No root is held here: Registry -> Slot -> TrackedWindow -> Registry would be
// a cycle. The process slot is cleared explicitly by tracker close/lease drop.
pub(crate) struct Ticket<T> {
    slot: Weak<Slot<T>>,
    generation: u64,
}

impl<T> Drop for Ticket<T> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.upgrade() {
            let mut state = slot.lock();
            let removed = if state.generation == self.generation {
                let removed = state.selected.take();
                slot.changed.notify_one();
                removed
            } else {
                None
            };
            drop(state);
            drop(removed);
        }
    }
}

struct Selection<T> {
    owner: Arc<Owner>,
    target: T,
}

struct State<T> {
    generation: u64,
    selected: Option<Selection<T>>,
    stopped: bool,
}

struct Slot<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                generation: 0,
                selected: None,
                stopped: false,
            }),
            changed: Condvar::new(),
        }
    }
}

impl<T> Slot<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn select(self: &Arc<Self>, owner: &Arc<Owner>, target: T) -> Result<Ticket<T>, Error> {
        let mut state = self.lock();
        if state.stopped || owner.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let generation = state
            .generation
            .checked_add(1)
            .ok_or(Error::ObservationLost)?;
        state.generation = generation;
        let removed = state.selected.replace(Selection {
            owner: owner.clone(),
            target,
        });
        self.changed.notify_one();
        drop(state);
        drop(removed);
        Ok(Ticket {
            slot: Arc::downgrade(self),
            generation,
        })
    }

    fn clear_owner(&self, owner: &Arc<Owner>) {
        let mut state = self.lock();
        let removed = if state
            .selected
            .as_ref()
            .is_some_and(|selected| Arc::ptr_eq(&selected.owner, owner))
        {
            let removed = state.selected.take();
            self.changed.notify_one();
            removed
        } else {
            None
        };
        drop(state);
        drop(removed);
    }

    fn current(&self, generation: u64) -> bool {
        let state = self.lock();
        !state.stopped
            && state.generation == generation
            && state
                .selected
                .as_ref()
                .is_some_and(|selected| !selected.owner.closed.load(Ordering::Acquire))
    }

    #[cfg(test)]
    fn stop(&self) {
        let mut state = self.lock();
        state.stopped = true;
        let removed = state.selected.take();
        self.changed.notify_one();
        drop(state);
        drop(removed);
    }
}

fn service_slot() -> &'static Mutex<Option<Arc<Slot<TrackedWindow>>>> {
    static SERVICE: OnceLock<Mutex<Option<Arc<Slot<TrackedWindow>>>>> = OnceLock::new();
    SERVICE.get_or_init(Mutex::default)
}

fn service() -> Result<Arc<Slot<TrackedWindow>>, Error> {
    let mut service = service_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = service.as_ref() {
        return Ok(slot.clone());
    }
    let slot = Arc::new(Slot::default());
    let worker = slot.clone();
    std::thread::Builder::new()
        .name("anyremote-drag-interest".into())
        .spawn(move || run(worker, Native::open, |target| target.validate().is_ok()))
        .map_err(|error| Error::io("start drag provider interest", error))?;
    *service = Some(slot.clone());
    Ok(slot)
}

trait Client {
    // Configures an unattached group. No provider is subscribed until attach.
    fn configure(&mut self, index: usize) -> bool;
    fn attach(&mut self, current: &dyn Fn() -> bool) -> bool;
    fn detach(&mut self) -> bool;
}

fn run<T: Clone, C: Client>(
    slot: Arc<Slot<T>>,
    mut open: impl FnMut(&T, &dyn Fn() -> bool) -> Option<C>,
    valid: impl Fn(&T) -> bool,
) {
    let mut previous = (0, false);
    let mut active: Option<C> = None;
    loop {
        let (generation, target) = {
            let mut state = slot.lock();
            while !state.stopped && previous == (state.generation, state.selected.is_some()) {
                state = slot.changed.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.stopped {
                break;
            }
            previous = (state.generation, state.selected.is_some());
            (
                state.generation,
                state
                    .selected
                    .as_ref()
                    .map(|selected| selected.target.clone()),
            )
        };
        // Removal/releases run on this MTA with neither actor mutex held. If
        // removal is uncertain, retain only this one group. A later selection
        // can retry it before attaching anything else; no timer or extra worker.
        if let Some(mut old) = active.take()
            && !old.detach()
        {
            active = Some(old);
            continue;
        }
        let Some(target) = target else {
            continue;
        };
        let current = || slot.current(generation) && valid(&target);
        if !current() {
            continue;
        }
        let Some(mut client) = open(&target, &current) else {
            continue;
        };
        let configured = (0..EVENTS.len()).all(|index| current() && client.configure(index));
        if !configured || !current() || !client.attach(&current) {
            continue;
        }
        // Add may finish after close/replacement. Never advertise or use its
        // result for the new selection; immediately remove that exact old group.
        if current() || !client.detach() {
            active = Some(client);
        }
    }
    if let Some(mut old) = active {
        let _ = old.detach();
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Constructed only after successful initialization on this same worker.
        unsafe { CoUninitialize() };
    }
}

struct Native {
    automation: IUIAutomation6,
    group: IUIAutomationEventHandlerGroup,
    element: Option<IUIAutomationElement>,
    handler: IUIAutomationEventHandler,
    hwnd: windows::Win32::Foundation::HWND,
    // Fields drop in declaration order: all COM references precede uninitialize.
    _apartment: Apartment,
}

impl Native {
    fn open(root: &TrackedWindow, current: &dyn Fn() -> bool) -> Option<Self> {
        current().then_some(())?;
        // SAFETY: This fresh dedicated worker owns no HWND and uses only an MTA.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }.ok()?;
        let apartment = Apartment;
        // SAFETY: Fixed OS UIA class, in-process COM activation on this MTA.
        let automation: IUIAutomation6 =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }.ok()?;
        current().then_some(())?;
        // SAFETY: Worker-owned UIA instance; bound provider waits, not an actor wait.
        unsafe {
            automation.SetConnectionTimeout(1_000).ok()?;
            automation.SetTransactionTimeout(1_000).ok()?;
        }
        current().then_some(())?;
        // SAFETY: Creates only a local collection. No element is subscribed yet.
        let group = unsafe { automation.CreateEventHandlerGroup() }.ok()?;
        Some(Self {
            automation,
            group,
            element: None,
            handler: EmptyHandler.into(),
            hwnd: root.hwnd(),
            _apartment: apartment,
        })
    }
}

impl Client for Native {
    fn configure(&mut self, index: usize) -> bool {
        // SAFETY: Adds one of six fixed events to the unattached group, with no content cache.
        unsafe {
            self.group.AddAutomationEventHandler(
                EVENTS[index],
                TreeScope_Subtree,
                None,
                &self.handler,
            )
        }
        .is_ok()
    }

    fn attach(&mut self, current: &dyn Fn() -> bool) -> bool {
        // SAFETY: Only the selected strong root is queried. Its identity and
        // generation are checked immediately before this call and again after it.
        let Ok(element) = (unsafe { self.automation.ElementFromHandle(self.hwnd) }) else {
            return false;
        };
        if !current() {
            return false;
        }
        // SAFETY: Complete six-event group, exact current element, this same MTA.
        if unsafe { self.automation.AddEventHandlerGroup(&element, &self.group) }.is_err() {
            return false;
        }
        self.element = Some(element);
        true
    }

    fn detach(&mut self) -> bool {
        let Some(element) = self.element.as_ref() else {
            return true;
        };
        // SAFETY: Exact element/group previously attached by this same MTA.
        // UIA removal is asynchronous; COM owns any late callback references.
        if unsafe {
            self.automation
                .RemoveEventHandlerGroup(element, &self.group)
        }
        .is_err()
        {
            return false;
        }
        self.element = None;
        true
    }
}

#[implement(IUIAutomationEventHandler)]
struct EmptyHandler;
impl IUIAutomationEventHandler_Impl for EmptyHandler_Impl {
    fn HandleAutomationEvent(
        &self,
        _sender: Ref<IUIAutomationElement>,
        _event: UIA_EVENT_ID,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "interest_tests.rs"]
mod tests;
