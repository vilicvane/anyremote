use super::*;
use std::cell::{Cell, RefCell};
use tempfile::tempdir;

const HOME: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);

struct Fake {
    here: Cell<Uuid>,
    viewer: Cell<Uuid>,
    desks: RefCell<Vec<Uuid>>,
    creates: Cell<u128>,
    named: RefCell<Vec<(Uuid, String)>>,
    switches: RefCell<Vec<Uuid>>,
    moves: RefCell<Vec<Uuid>>,
    shell_down: Cell<bool>,
    reject_switch: Cell<bool>,
    switch_elsewhere: Cell<bool>,
    move_elsewhere: Cell<bool>,
}

impl Fake {
    fn new() -> Self {
        Self {
            here: Cell::new(HOME),
            viewer: Cell::new(HOME),
            desks: RefCell::new(vec![HOME, OTHER]),
            creates: Cell::new(0),
            named: Default::default(),
            switches: Default::default(),
            moves: Default::default(),
            shell_down: Cell::new(false),
            reject_switch: Cell::new(false),
            switch_elsewhere: Cell::new(false),
            move_elsewhere: Cell::new(false),
        }
    }
}

impl Desktops for Fake {
    fn current(&self) -> Result<Uuid, String> {
        Ok(self.here.get())
    }
    fn window(&self) -> Result<Uuid, String> {
        Ok(self.viewer.get())
    }
    fn on_current(&self) -> bool {
        self.here.get() == self.viewer.get()
    }
    fn list(&self) -> Result<Vec<Uuid>, String> {
        if self.shell_down.get() {
            return Err("Explorer unavailable".into());
        }
        Ok(self.desks.borrow().clone())
    }
    fn create(&self) -> Result<Uuid, String> {
        self.creates.set(self.creates.get() + 1);
        let id = Uuid::from_u128(self.creates.get() + 10);
        self.desks.borrow_mut().push(id);
        Ok(id)
    }
    fn name(&self, id: Uuid, name: &str) -> Result<(), String> {
        self.named.borrow_mut().push((id, name.to_owned()));
        Ok(())
    }
    fn place(&self, id: Uuid) -> Result<(), String> {
        self.moves.borrow_mut().push(id);
        self.viewer.set(id);
        if self.move_elsewhere.get() {
            self.here.set(OTHER);
        }
        Ok(())
    }
    fn switch(&self, id: Uuid, _: Uuid) -> Result<(), String> {
        self.switches.borrow_mut().push(id);
        if self.reject_switch.get() {
            return Err("Switch denied".into());
        }
        self.here.set(if self.switch_elsewhere.get() {
            OTHER
        } else {
            id
        });
        Ok(())
    }
}

#[test]
fn version_gate_includes_the_minimum_patch_and_target_families() {
    assert!(!supported(22631, 9999));
    assert!(!supported(26100, 2604));
    assert!(supported(26100, 2605));
    assert!(supported(26200, 8117));
    assert!(supported(26300, 9974));
    assert!(!supported(26500, 1));
}

#[test]
fn same_profile_uses_the_persisted_guid_even_after_reorder_or_user_rename() {
    let dir = tempdir().unwrap();
    let shell = Fake::new();
    let open = |profile, name| {
        let app = TaskView::new(dir.path().to_owned());
        app.enter_with(profile, name, &|| true, &shell).unwrap()
    };
    assert_eq!(open("one", "Studio"), Enter::Switched);
    let first = shell.viewer.get();
    shell.desks.borrow_mut().reverse();
    shell.here.set(HOME);
    assert_eq!(open("one", "Updated"), Enter::Switched);
    assert_eq!(shell.viewer.get(), first);
    assert_eq!(open("two", "Studio"), Enter::Switched);
    assert_ne!(first, shell.viewer.get());
    assert_eq!(shell.creates.get(), 2);
    assert_eq!(shell.named.borrow().len(), 2);
}

#[test]
fn leaving_remote_desktop_returns_to_origin_or_places_window_on_active_desktop() {
    let dir = tempdir().unwrap();
    let shell = Fake::new();
    let app = TaskView::new(dir.path().to_owned());
    assert_eq!(
        app.enter_with("remote-1", "Studio", &|| true, &shell)
            .unwrap(),
        Enter::Switched
    );
    let dedicated = shell.here.get();
    assert_ne!(dedicated, HOME);

    // Case 1: user is still on `dedicated` and switches back to a standalone APP window.
    app.leave_with("remote-1", true, &|| true, &shell).unwrap();
    assert_eq!(shell.here.get(), HOME);
    assert_eq!(shell.viewer.get(), HOME);

    // Case 2: user manually switched to `OTHER`, while viewer was parked on `HOME`.
    shell.here.set(OTHER);
    shell.viewer.set(HOME);
    app.leave_with("remote-1", true, &|| true, &shell).unwrap();
    assert_eq!(shell.here.get(), OTHER);
    assert_eq!(shell.viewer.get(), OTHER);
}

#[test]
fn only_a_successful_inventory_replaces_a_deleted_desktop_after_shell_restart() {
    let dir = tempdir().unwrap();
    let app = TaskView::new(dir.path().to_owned());
    let shell = Fake::new();
    let open = || app.enter_with("one", "Studio", &|| true, &shell);
    assert_eq!(open().unwrap(), Enter::Switched);
    let stale = shell.viewer.get();
    shell.here.set(HOME);
    shell.viewer.set(HOME);
    shell.desks.borrow_mut().retain(|id| *id != stale);
    shell.shell_down.set(true);
    assert!(open().unwrap_err().can_fallback());
    assert_eq!(shell.creates.get(), 1);
    shell.shell_down.set(false);
    assert_eq!(open().unwrap(), Enter::Switched);
    assert_ne!(shell.viewer.get(), stale);
    assert_eq!(shell.creates.get(), 2);
}

#[test]
fn manual_switch_during_placement_or_activation_is_never_reversed() {
    for during_placement in [true, false] {
        let dir = tempdir().unwrap();
        let app = TaskView::new(dir.path().to_owned());
        let shell = Fake::new();
        shell.switch_elsewhere.set(!during_placement);
        shell.move_elsewhere.set(during_placement);
        assert_eq!(
            app.enter_with("id", "Studio", &|| true, &shell).unwrap(),
            Enter::Cancelled
        );
        assert_eq!(shell.here.get(), OTHER);
        assert_eq!(shell.moves.borrow().len(), 1);
        assert_eq!(
            shell.switches.borrow().len(),
            usize::from(!during_placement)
        );
    }
}

#[test]
fn failed_switch_offers_local_fullscreen_only_after_the_viewer_is_back() {
    let dir = tempdir().unwrap();
    let app = TaskView::new(dir.path().to_owned());
    let shell = Fake::new();
    shell.reject_switch.set(true);
    let failed = app
        .enter_with("id", "Studio", &|| true, &shell)
        .unwrap_err();
    assert!(failed.can_fallback());
    assert_eq!(shell.viewer.get(), HOME);
    assert_eq!(shell.moves.borrow().last(), Some(&HOME));
    assert_eq!(shell.switches.borrow().len(), 1);
}

#[test]
fn cancelled_or_concurrent_open_does_not_create_a_second_desktop_or_change_focus() {
    let dir = tempdir().unwrap();
    let app = TaskView::new(dir.path().to_owned());
    let shell = Fake::new();
    assert_eq!(
        app.enter_with("id", "Studio", &|| false, &shell).unwrap(),
        Enter::Cancelled
    );
    let _previous = app.bindings.lock().unwrap();
    let busy = app
        .enter_with("id", "Studio", &|| true, &shell)
        .unwrap_err();
    assert!(busy.can_fallback());
    assert_eq!(shell.creates.get(), 0);
    assert!(shell.switches.borrow().is_empty());
}

#[test]
fn unreadable_bindings_do_not_create_or_overwrite_a_user_desktop() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("task-view-desktops.json");
    fs::write(&file, "broken").unwrap();
    let app = TaskView::new(dir.path().to_owned());
    let shell = Fake::new();
    assert!(
        app.enter_with("id", "Studio", &|| true, &shell)
            .unwrap_err()
            .can_fallback()
    );
    assert_eq!(shell.creates.get(), 0);
    assert_eq!(fs::read_to_string(file).unwrap(), "broken");
}
