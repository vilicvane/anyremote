use super::*;
use std::{
    sync::mpsc,
    thread::{self, JoinHandle, ThreadId},
    time::Duration,
};

#[derive(Clone)]
struct Root {
    id: u8,
    live: Arc<AtomicBool>,
}
impl Root {
    fn new(id: u8) -> Self {
        Self {
            id,
            live: Arc::new(AtomicBool::new(true)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Open(u8),
    Configure(u8, usize),
    Attach(u8),
    Detach(u8),
    Close(u8),
}

struct Fake {
    id: u8,
    events: mpsc::Sender<(ThreadId, Event)>,
    fail: Option<usize>,
    fail_detach_once: bool,
    block: Option<mpsc::Receiver<()>>,
}
impl Fake {
    fn send(&self, event: Event) {
        let _ = self.events.send((thread::current().id(), event));
    }
}
impl Client for Fake {
    fn configure(&mut self, index: usize) -> bool {
        self.send(Event::Configure(self.id, index));
        self.fail != Some(index)
    }
    fn attach(&mut self, _current: &dyn Fn() -> bool) -> bool {
        self.send(Event::Attach(self.id));
        if let Some(block) = self.block.take() {
            let _ = block.recv();
        }
        true
    }
    fn detach(&mut self) -> bool {
        self.send(Event::Detach(self.id));
        !std::mem::take(&mut self.fail_detach_once)
    }
}
impl Drop for Fake {
    fn drop(&mut self) {
        self.send(Event::Close(self.id));
    }
}

struct Fixture {
    slot: Arc<Slot<Root>>,
    events: mpsc::Receiver<(ThreadId, Event)>,
    worker: Option<JoinHandle<()>>,
    unblock: Option<mpsc::Sender<()>>,
    thread: Option<ThreadId>,
}
impl Fixture {
    fn new(block_first: bool, fail_first: Option<usize>) -> Self {
        Self::with_removal(block_first, fail_first, false)
    }

    fn with_removal(block_first: bool, fail_first: Option<usize>, fail_detach_once: bool) -> Self {
        let slot = Arc::new(Slot::default());
        let worker_slot = slot.clone();
        let (tx, events) = mpsc::channel();
        let (unblock, blocked) = mpsc::channel();
        let mut block = block_first.then_some(blocked);
        let mut fail = fail_first;
        let mut fail_detach = fail_detach_once;
        let worker = thread::spawn(move || {
            run(
                worker_slot,
                move |root: &Root, _current| {
                    let client = Fake {
                        id: root.id,
                        events: tx.clone(),
                        fail: fail.take(),
                        fail_detach_once: std::mem::take(&mut fail_detach),
                        block: block.take(),
                    };
                    client.send(Event::Open(root.id));
                    Some(client)
                },
                |root| root.live.load(Ordering::Acquire),
            )
        });
        Self {
            slot,
            events,
            worker: Some(worker),
            unblock: Some(unblock),
            thread: None,
        }
    }

    fn expect(&mut self, event: Event) {
        let (thread, actual) = self.events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_ne!(thread, thread::current().id());
        if let Some(expected) = self.thread {
            assert_eq!(thread, expected);
        }
        self.thread = Some(thread);
        assert_eq!(actual, event);
    }

    fn subscribed(&mut self, id: u8) {
        self.expect(Event::Open(id));
        for index in 0..6 {
            self.expect(Event::Configure(id, index));
        }
        self.expect(Event::Attach(id));
    }

    fn removed(&mut self, id: u8) {
        self.expect(Event::Detach(id));
        self.expect(Event::Close(id));
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.slot.stop();
        // Disconnect also releases a deliberately blocked test-only Add.
        drop(self.unblock.take());
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

#[test]
fn replacing_trackers_keeps_only_latest_and_old_lease_cannot_clear_it() {
    let mut fixture = Fixture::new(true, None);
    let a = Arc::new(Owner::default());
    let b = Arc::new(Owner::default());
    let first = fixture.slot.select(&a, Root::new(1)).unwrap();
    fixture.subscribed(1);
    let second = fixture.slot.select(&b, Root::new(2)).unwrap();
    drop(first);
    fixture.slot.clear_owner(&a);
    assert!(fixture.slot.current(second.generation));
    let third = fixture.slot.select(&a, Root::new(3)).unwrap();
    drop(second);
    b.closed.store(true, Ordering::Release);
    fixture.slot.clear_owner(&b);
    assert!(fixture.slot.current(third.generation));
    // These actor operations completed while the old provider Add was blocked.
    fixture.unblock.take().unwrap().send(()).unwrap();
    fixture.removed(1);
    fixture.subscribed(3); // Root 2 was never sent to the provider.
    drop(third);
    fixture.removed(3);
    assert!(fixture.slot.lock().selected.is_none());
}

#[test]
fn group_configuration_failure_never_subscribes_and_new_generation_retries() {
    let mut fixture = Fixture::new(false, Some(2));
    let owner = Arc::new(Owner::default());
    let first = fixture.slot.select(&owner, Root::new(1)).unwrap();
    fixture.expect(Event::Open(1));
    for index in 0..3 {
        fixture.expect(Event::Configure(1, index));
    }
    fixture.expect(Event::Close(1));
    assert!(fixture.events.try_recv().is_err());
    let second = fixture.slot.select(&owner, Root::new(2)).unwrap();
    drop(first);
    fixture.subscribed(2);
    drop(second);
    fixture.removed(2);
}

#[test]
fn close_during_attach_clears_target_immediately_and_removes_late_group() {
    let mut fixture = Fixture::new(true, None);
    let owner = Arc::new(Owner::default());
    let root = Root::new(1);
    let weak = Arc::downgrade(&root.live);
    let lease = fixture.slot.select(&owner, root).unwrap();
    fixture.subscribed(1);
    owner.closed.store(true, Ordering::Release);
    fixture.slot.clear_owner(&owner);
    assert!(fixture.slot.lock().selected.is_none());
    assert!(!fixture.slot.current(lease.generation));
    assert!(matches!(
        fixture.slot.select(&owner, Root::new(2)),
        Err(Error::Closed)
    ));
    fixture.unblock.take().unwrap().send(()).unwrap();
    fixture.removed(1);
    drop(fixture); // Actual worker completion, not just an empty desired slot.
    assert!(weak.upgrade().is_none());
}

#[test]
fn invalidated_strong_root_after_native_call_removes_its_late_group() {
    let mut fixture = Fixture::new(true, None);
    let owner = Arc::new(Owner::default());
    let root = Root::new(1);
    let live = root.live.clone();
    let _lease = fixture.slot.select(&owner, root).unwrap();
    fixture.subscribed(1);
    live.store(false, Ordering::Release);
    fixture.unblock.take().unwrap().send(()).unwrap();
    fixture.removed(1);
    assert!(fixture.events.try_recv().is_err());
}

#[test]
fn empty_com_handler_accepts_late_callbacks_without_any_target_or_state() {
    let handler: IUIAutomationEventHandler = EmptyHandler.into();
    assert_eq!(
        EVENTS.map(|event| event.0),
        [20026, 20027, 20028, 20029, 20030, 20031]
    );
    for event in EVENTS {
        // SAFETY: Invokes our empty COM implementation; it never dereferences sender.
        unsafe { handler.HandleAutomationEvent(None, event) }.unwrap();
    }
}

#[test]
fn uncertain_remove_retains_one_group_and_next_selection_can_recover() {
    let mut fixture = Fixture::with_removal(false, None, true);
    let owner = Arc::new(Owner::default());
    let first = fixture.slot.select(&owner, Root::new(1)).unwrap();
    fixture.subscribed(1);
    let second = fixture.slot.select(&owner, Root::new(2)).unwrap();
    fixture.expect(Event::Detach(1)); // This exact call fails; root 2 is not added.
    let third = fixture.slot.select(&owner, Root::new(3)).unwrap();
    fixture.removed(1);
    fixture.subscribed(3);
    drop(first);
    drop(second);
    assert!(fixture.slot.current(third.generation));
    drop(third);
    fixture.removed(3);
}

#[test]
fn target_destructors_run_outside_slot_lock_on_replace_close_and_lease_drop() {
    struct Target {
        slot: Weak<Slot<Target>>,
        results: mpsc::Sender<bool>,
    }
    impl Drop for Target {
        fn drop(&mut self) {
            let unlocked = self.slot.upgrade().unwrap().state.try_lock().is_ok();
            self.results.send(unlocked).unwrap();
        }
    }
    let slot = Arc::new(Slot::default());
    let (results, observed) = mpsc::channel();
    let target = || Target {
        slot: Arc::downgrade(&slot),
        results: results.clone(),
    };
    let owner = Arc::new(Owner::default());
    let first = slot.select(&owner, target()).unwrap();
    let second = slot.select(&owner, target()).unwrap();
    assert!(observed.recv().unwrap());
    slot.clear_owner(&owner);
    assert!(observed.recv().unwrap());
    let third = slot.select(&owner, target()).unwrap();
    drop(first);
    drop(second);
    assert!(slot.current(third.generation));
    drop(third);
    assert!(observed.recv().unwrap());
}
