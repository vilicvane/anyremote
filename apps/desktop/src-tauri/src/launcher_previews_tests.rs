use super::*;
use std::cell::RefCell;
use windows::Win32::{
    Storage::EnhancedStorage::PKEY_AppUserModel_ID,
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
    UI::{
        Shell::{
            GetWindowSubclass,
            PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
        },
        WindowsAndMessaging::{
            IsWindow, IsWindowVisible, SendMessageW, WA_ACTIVE, WA_CLICKACTIVE, WINDOW_EX_STYLE,
            WS_OVERLAPPEDWINDOW,
        },
    },
};

struct Apartment;

impl Apartment {
    fn new() -> Self {
        // SAFETY: this test thread owns the matching CoUninitialize in Drop.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap() };
        Self
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: new initialized COM successfully on this same test thread.
        unsafe { CoUninitialize() };
    }
}

struct HiddenWindow(Option<HWND>);

impl HiddenWindow {
    fn new() -> Self {
        // SAFETY: this thread creates and owns a standard hidden window. No
        // WS_VISIBLE, ShowWindow, taskbar registration, or message pump is used.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("AnyRemote launcher preview test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        Self(Some(hwnd))
    }

    fn handle(&self) -> HWND {
        self.0.unwrap()
    }

    fn destroy(&mut self) {
        let hwnd = self.0.take().unwrap();
        // SAFETY: this thread exclusively owns this still-live hidden window.
        unsafe { DestroyWindow(hwnd).unwrap() };
    }
}

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        if let Some(hwnd) = self.0.take() {
            // SAFETY: ensure failed assertions also destroy our hidden window.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

#[test]
fn discovery_keeps_distinct_windows_of_one_app_and_omits_offline_targets() {
    let mut directory = Directory::demo().unwrap();
    let first = directory.windows[0].clone();
    let mut second = first.clone();
    second.id = "second-top-level-window".into();
    second.title = "Second document".into();

    let mut offline_app = directory
        .applications
        .iter()
        .find(|app| app.id == first.application_id)
        .unwrap()
        .clone();
    let mut offline_backend = directory
        .backends
        .iter()
        .find(|backend| backend.id == offline_app.backend_id)
        .unwrap()
        .clone();
    offline_backend.id = "offline-test-backend".into();
    offline_backend.status = "offline".into();
    offline_app.id = "offline-test-app".into();
    offline_app.backend_id = offline_backend.id.clone();
    let mut offline_window = first.clone();
    offline_window.id = "offline-window".into();
    offline_window.application_id = offline_app.id.clone();
    directory.backends.push(offline_backend);
    directory.applications.push(offline_app);
    directory.windows = vec![first.clone(), second.clone(), offline_window];

    let discovered = entries(&directory);

    assert_eq!(discovered.len(), 2);
    assert_eq!(discovered[0].window_id, first.id);
    assert_eq!(discovered[1].window_id, second.id);
    assert!(discovered[0].title.ends_with(&first.title));
    assert!(discovered[1].title.ends_with(&second.title));

    // Windows that are already mapped already have their own native taskbar
    // entry and must be excluded from AnyRemote's taskbar preview group.
    directory.mappings.push(crate::model::Mapping {
        window_id: first.id.clone(),
    });
    let unmapped = entries(&directory);
    assert_eq!(unmapped.len(), 1);
    assert_eq!(unmapped[0].window_id, second.id);
}

#[test]
fn taskbar_projection_waits_for_explorer_and_retries_only_on_button_creation() {
    let attempts = Rc::new(RefCell::new(Vec::new()));
    let observed = attempts.clone();
    let watch = ShellWatch {
        created_message: 1,
        taskbar_recreated_message: 2,
        state: Cell::new(WatchState::WaitingForButton),
        project: Box::new(move |_, replay| {
            let mut seen = observed.borrow_mut();
            seen.push(replay);
            if seen.len() == 1 {
                Err("E_NOTIMPL".into())
            } else {
                Ok(())
            }
        }),
    };
    let hwnd = HWND::default();
    watch.update(hwnd, false);
    assert!(attempts.borrow().is_empty());
    watch.update(hwnd, true);
    watch.update(hwnd, false);
    watch.update(hwnd, false);
    assert_eq!(*attempts.borrow(), [true]);
    watch.update(hwnd, true);
    watch.update(hwnd, false);
    assert_eq!(*attempts.borrow(), [true, true, false]);
}

#[test]
fn directory_updates_during_shell_calls_project_latest_then_discard_retired_work() {
    let directory = Rc::new(Cell::new(1));
    let reads = Rc::new(RefCell::new(Vec::new()));
    let observed = reads.clone();
    let watch: Rc<ShellWatch> = Rc::new_cyclic(|watch: &std::rc::Weak<ShellWatch>| {
        let watch = watch.clone();
        ShellWatch {
            created_message: 1,
            taskbar_recreated_message: 2,
            state: Cell::new(WatchState::WaitingForButton),
            project: Box::new(move |parent, replay| {
                let watch = watch.upgrade().unwrap();
                let revision = directory.get();
                observed.borrow_mut().push((revision, replay));
                match revision {
                    1 => {
                        directory.set(2);
                        watch.update(parent, false);
                        directory.set(3);
                        watch.update(parent, false);
                    }
                    3 => {
                        directory.set(4);
                        watch.update(parent, true);
                        watch.update(parent, false);
                        return Err("previous Explorer button disappeared".into());
                    }
                    4 => {
                        directory.set(5);
                        watch.update(parent, false);
                        watch.state.set(WatchState::Retired);
                    }
                    _ => unreachable!(),
                }
                Ok(())
            }),
        }
    });
    watch.update(HWND::default(), true);
    assert_eq!(*reads.borrow(), [(1, true), (3, false), (4, true)]);
    assert!(watch.state.get() == WatchState::Retired);
}

#[test]
fn taskbar_button_created_returns_when_launcher_stderr_reader_has_closed() {
    use std::{
        io::{Read, Write},
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    use windows::Win32::{
        System::{
            StationsAndDesktops::{
                CloseDesktop, CreateDesktopW, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
                SetThreadDesktop,
            },
            Threading::GetCurrentThreadId,
        },
        UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow},
    };

    const CHILD: &str = "ANYREMOTE_TASKBAR_BROKEN_PIPE_TEST";
    if std::env::var_os(CHILD).is_none() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "shell::launcher::tests::taskbar_button_created_returns_when_launcher_stderr_reader_has_closed",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(0x0800_0000)
            .spawn()
            .unwrap();
        drop(child.stderr.take());
        child.stdin.take().unwrap().write_all(b"1").unwrap();
        assert!(child.wait().unwrap().success());
        return;
    }

    // The parent closes the only read handle BEFORE releasing the child.
    std::io::stdin().read_exact(&mut [0]).unwrap();
    assert!(std::io::stderr().lock().write_all(b"pipe probe").is_err());

    let name: Vec<_> = format!("AnyRemotePreviewTest-{}\0", std::process::id())
        .encode_utf16()
        .collect();
    // SAFETY: the fresh test thread owns no HWNDs or hooks. The private
    // desktop is never switched into view and is used only by this child.
    let (original, private) = unsafe {
        let original = GetThreadDesktop(GetCurrentThreadId()).unwrap();
        let private = CreateDesktopW(
            PCWSTR(name.as_ptr()),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            0x1000_0000,
            None,
        )
        .unwrap();
        SetThreadDesktop(private).unwrap();
        (original, private)
    };
    {
        let _apartment = Apartment::new();
        let window = HiddenWindow::new();
        // SAFETY: all HWNDs and COM objects below belong to this private
        // desktop's STA. The empty directory needs no Explorer tab operations.
        unsafe {
            let _ = ShowWindow(window.handle(), SW_SHOWNOACTIVATE);
            let group = Group {
                backend_id: "test-backend".into(),
                aumid: remote_anchor_id("test-backend"),
                entries: RefCell::new(Vec::new()),
                parent: window.handle(),
                proxies: RefCell::default(),
                tabs: RefCell::default(),
                activate: Rc::new(|_, _| {}),
                close: Rc::new(|_, _| {}),
                reader: None,
                alive: Arc::new(AtomicBool::new(true)),
            };
            assert!(group.can_register());
            let message = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
            assert_ne!(message, 0);
            let watch = Rc::new(ShellWatch {
                created_message: message,
                taskbar_recreated_message: 0,
                state: Cell::new(WatchState::WaitingForButton),
                project: Box::new(move |_, _| group.register().map_err(|e| e.to_string())),
            });
            let data = Rc::into_raw(watch.clone());
            assert!(
                SetWindowSubclass(
                    window.handle(),
                    Some(shell_proc),
                    SHELL_WATCH_ID,
                    data as usize
                )
                .as_bool()
            );
            SendMessageW(window.handle(), message, None, None);
            assert!(
                watch.state.get() == WatchState::Ready,
                "the taskbar callback did not complete"
            );
        }
    }
    // SAFETY: the private HWND/subclass and STA are gone. Only the created
    // desktop handle is closed; the original thread desktop is borrowed.
    unsafe {
        SetThreadDesktop(original).unwrap();
        CloseDesktop(private).unwrap();
    }
}

#[test]
fn hidden_previews_route_activation_ignore_close_and_follow_parent_lifetime() {
    let _apartment = Apartment::new();
    let mut parent = HiddenWindow::new();
    let aumid = remote_anchor_id("studio");
    super::super::windows::install(parent.handle(), &aumid, false).unwrap();
    let activated = Rc::new(RefCell::new(Vec::new()));
    let captured = activated.clone();
    let callback: Activate = Rc::new(move |window_id, alive| {
        captured.borrow_mut().push((window_id, alive));
    });
    let closed = Rc::new(RefCell::new(Vec::new()));
    let captured_close = closed.clone();
    let close_callback: ClosePreview = Rc::new(move |window_id, alive| {
        captured_close.borrow_mut().push((window_id, alive));
    });
    install_group(
        parent.handle(),
        "studio",
        &aumid,
        vec![
            Entry {
                window_id: "editor-window".into(),
                title: "Editor".into(),
                application_id: "code".into(),
                aspect_size: None,
            },
            Entry {
                window_id: "music-window".into(),
                title: "Music".into(),
                application_id: "music".into(),
                aspect_size: None,
            },
        ],
        PreviewCallbacks {
            activate: callback,
            close: close_callback,
        },
        false,
        None,
    )
    .unwrap();

    let mut data = 0;
    // SAFETY: the live parent owns the subclass's Box<Rc<Group>>. All access
    // stays on its creating thread; the cloned Rc spans parent destruction.
    let group = unsafe {
        assert!(
            GetWindowSubclass(
                parent.handle(),
                Some(parent_proc),
                SUBCLASS_ID,
                Some(&mut data)
            )
            .as_bool()
        );
        Rc::clone(&*(data as *const Rc<Group>))
    };
    assert!(group.proxies.borrow().is_empty());
    group.populate(|| true, Rc::new(TestTabs::default()));
    let proxies: Vec<_> = group
        .proxies
        .borrow()
        .iter()
        .map(|proxy| proxy.hwnd.get())
        .collect();
    assert_eq!(proxies.len(), 2);
    // A late TaskbarButtonCreated after dismissal must not call Shell APIs
    // against the hidden parent's absent button or retire any proxy.
    group.register().unwrap();

    // SAFETY: these are live, same-thread HWNDs. Directly exercising their
    // message handlers does not show them or register any tab with Explorer.
    unsafe {
        assert!(!IsWindowVisible(parent.handle()).as_bool());
        for hwnd in &proxies {
            assert!(IsWindow(Some(*hwnd)).as_bool());
            assert!(!IsWindowVisible(*hwnd).as_bool());
            // A successful RegisterTab does not repair an AppID mismatch:
            // every proxy must share the launcher's explicit window identity
            // and opt out of desktop Aero Peek live-preview windows.
            let store: IPropertyStore = SHGetPropertyStoreForWindow(*hwnd).unwrap();
            assert_eq!(
                store.GetValue(&PKEY_AppUserModel_ID).unwrap().to_string(),
                aumid
            );
            let yes = BOOL(1);
            DwmSetWindowAttribute(
                *hwnd,
                DWMWA_DISALLOW_PEEK,
                (&yes as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            )
            .unwrap();
            assert_eq!(
                SendMessageW(*hwnd, WM_DWMSENDICONICLIVEPREVIEWBITMAP, None, None),
                LRESULT(0)
            );
            SendMessageW(*hwnd, WM_ACTIVATE, Some(WPARAM(WA_INACTIVE as usize)), None);
        }
        assert!(activated.borrow().is_empty());
        SendMessageW(
            proxies[0],
            WM_ACTIVATE,
            Some(WPARAM(WA_ACTIVE as usize)),
            None,
        );
        SendMessageW(
            proxies[1],
            WM_ACTIVATE,
            Some(WPARAM(WA_CLICKACTIVE as usize)),
            None,
        );
    }

    {
        let calls = activated.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "editor-window");
        assert_eq!(calls[1].0, "music-window");
        assert!(calls.iter().all(|(_, alive)| alive.load(Ordering::Acquire)));
    }

    // SAFETY: close messages on thumbnail previews forward a remote WM_CLOSE
    // request without prematurely destroying the local proxy HWND (it retires
    // when the remote catalog confirms close).
    unsafe {
        for hwnd in &proxies {
            SendMessageW(*hwnd, WM_CLOSE, None, None);
            assert!(IsWindow(Some(*hwnd)).as_bool());
            SendMessageW(*hwnd, WM_SYSCOMMAND, Some(WPARAM(SC_CLOSE as usize)), None);
            assert!(IsWindow(Some(*hwnd)).as_bool());
        }
    }
    assert_eq!(activated.borrow().len(), 2);
    assert_eq!(closed.borrow().len(), 2);
    assert_eq!(closed.borrow()[0].0, "editor-window");
    assert_eq!(closed.borrow()[1].0, "music-window");
    assert!(group.alive.load(Ordering::Acquire));

    let noop = || PreviewCallbacks {
        activate: Rc::new(|_, _| {}),
        close: Rc::new(|_, _| {}),
    };
    let entries = group.entries.borrow().clone();
    install_group(
        parent.handle(),
        "studio",
        &aumid,
        entries.clone(),
        noop(),
        false,
        None,
    )
    .unwrap();
    assert!(group.alive.load(Ordering::Acquire));
    let mut updated = entries;
    updated[0].title = "Renamed editor".into();
    install_group(
        parent.handle(),
        "studio",
        &aumid,
        updated.clone(),
        noop(),
        false,
        None,
    )
    .unwrap();
    assert!(group.alive.load(Ordering::Acquire));
    let mut title = [0; 40];
    // SAFETY: the original hidden proxy remains live on this test thread.
    let len =
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(proxies[0], &mut title) };
    assert_eq!(
        String::from_utf16(&title[..len as usize]).unwrap(),
        "Renamed editor"
    );
    updated.pop();
    install_group(
        parent.handle(),
        "studio",
        &aumid,
        updated,
        noop(),
        false,
        None,
    )
    .unwrap();
    assert!(!group.alive.load(Ordering::Acquire));

    parent.destroy();

    assert!(!group.alive.load(Ordering::Acquire));
    assert!(
        activated
            .borrow()
            .iter()
            .all(|(_, alive)| !alive.load(Ordering::Acquire))
    );
    assert!(
        group
            .proxies
            .borrow()
            .iter()
            .all(|proxy| proxy.hwnd.get().is_invalid())
    );
    // SAFETY: IsWindow accepts stale HWND values solely to query their validity.
    unsafe {
        assert!(proxies.iter().all(|hwnd| !IsWindow(Some(*hwnd)).as_bool()));
    }
}

#[derive(Default)]
struct TestTabs {
    attempted: Cell<usize>,
    flushes: Cell<usize>,
    flushes_with_live_removed: Cell<usize>,
    capacity: Cell<Option<usize>>,
    // A transient add failure on a specific index.
    skip: Cell<Option<usize>>,
    capacity_error: Cell<Option<HRESULT>>,
    registered: RefCell<Vec<HWND>>,
    removed: RefCell<Vec<HWND>>,
    last_removed: Cell<HWND>,
}

impl Tabs for TestTabs {
    fn add(&self, hwnd: HWND) -> Result<()> {
        let index = self.attempted.get();
        self.attempted.set(index + 1);
        // A synchronous activation during AddTab must be inert before admission.
        // SAFETY: the HWND is owned by this STA and only gets a test notification.
        unsafe {
            SendMessageW(hwnd, WM_ACTIVATE, Some(WPARAM(WA_ACTIVE as usize)), None);
        }
        if self.skip.get() == Some(index) {
            return Err(Error::new(E_FAIL, "rejected target"));
        }
        let mut registered = self.registered.borrow_mut();
        if self.capacity.get() == Some(registered.len()) {
            return Err(Error::new(
                self.capacity_error
                    .get()
                    .unwrap_or(HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)),
                "full",
            ));
        }
        registered.push(hwnd);
        Ok(())
    }
    fn remove(&self, hwnd: HWND) {
        // DeleteTab must always observe a still-live HWND.
        // SAFETY: read-only validity query on this STA.
        assert!(unsafe { IsWindow(Some(hwnd)).as_bool() });
        self.last_removed.set(hwnd);
        self.removed.borrow_mut().push(hwnd);
        self.registered.borrow_mut().retain(|old| *old != hwnd);
    }
    fn flush_shell(&self) {
        self.flushes.set(self.flushes.get() + 1);
        let last = self.last_removed.get();
        // SAFETY: verify flush_shell drains Explorer BEFORE DestroyWindow runs.
        if !last.is_invalid() && unsafe { IsWindow(Some(last)).as_bool() } {
            self.flushes_with_live_removed
                .set(self.flushes_with_live_removed.get() + 1);
        }
    }
}

#[test]
fn shell_capacity_preserves_mounted_proxies_and_retires_failed_tabs_and_pending_clicks() {
    let _apartment = Apartment::new();
    let mut parent = HiddenWindow::new();
    let entries: Vec<_> = (0..40)
        .map(|i| Entry {
            window_id: format!("target-{i}"),
            title: format!("Title {i}"),
            application_id: "code".into(),
            aspect_size: None,
        })
        .collect();
    let clicked = Rc::new(RefCell::new(Vec::new()));
    let observed = clicked.clone();
    let callbacks = PreviewCallbacks {
        activate: Rc::new(move |id, live| observed.borrow_mut().push((id, live))),
        close: Rc::new(|_, _| {}),
    };
    let aumid = remote_anchor_id("studio");
    install_group(
        parent.handle(),
        "studio",
        &aumid,
        entries.clone(),
        callbacks.clone(),
        false,
        None,
    )
    .unwrap();
    let mut data = 0;
    // SAFETY: clone the group from the owned hidden parent before any native operation.
    let group = unsafe {
        assert!(
            GetWindowSubclass(
                parent.handle(),
                Some(parent_proc),
                SUBCLASS_ID,
                Some(&mut data)
            )
            .as_bool()
        );
        Rc::clone(&*(data as *const Rc<Group>))
    };
    let tabs = Rc::new(TestTabs::default());
    tabs.capacity.set(Some(25));
    tabs.skip.set(Some(3));
    group.populate(|| true, tabs.clone());
    assert!(clicked.borrow().is_empty());
    let exposed = tabs.registered.borrow().clone();
    assert_eq!(exposed.len(), 25);
    assert_eq!(tabs.attempted.get(), 27);
    assert!(tabs.removed.borrow().is_empty());
    assert_eq!(group.proxies.borrow().len(), 25);
    assert_eq!(group.entries.borrow().len(), 40);
    assert_eq!(group.proxies.borrow()[3].target.window_id, "target-4");
    // SAFETY: test-owned HWND on the current STA.
    unsafe {
        SendMessageW(
            exposed[24],
            WM_ACTIVATE,
            Some(WPARAM(WA_ACTIVE as usize)),
            None,
        );
    }
    assert_eq!(clicked.borrow()[0].0, "target-25");
    assert!(clicked.borrow()[0].1.load(Ordering::Acquire));
    let mut replacement = entries.clone();
    replacement.remove(25);
    install_group(
        parent.handle(),
        "studio",
        &aumid,
        replacement,
        callbacks,
        false,
        None,
    )
    .unwrap();
    assert!(tabs.registered.borrow().is_empty());
    assert!(!clicked.borrow()[0].1.load(Ordering::Acquire));
    assert!(exposed.iter().all(|h| {
        // SAFETY: validity-only query of retired test HWND values.
        unsafe { !IsWindow(Some(*h)).as_bool() }
    }));
    let mut data = 0;
    // SAFETY: the same hidden parent now owns the replacement group.
    let next = unsafe {
        assert!(
            GetWindowSubclass(
                parent.handle(),
                Some(parent_proc),
                SUBCLASS_ID,
                Some(&mut data)
            )
            .as_bool()
        );
        Rc::clone(&*(data as *const Rc<Group>))
    };
    tabs.attempted.set(0);
    tabs.skip.set(None);
    tabs.capacity.set(Some(29));
    tabs.capacity_error
        .set(Some(HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)));
    next.populate(|| true, tabs.clone());
    assert_eq!(tabs.registered.borrow().len(), 29);
    assert_eq!(tabs.attempted.get(), 30);
    assert!(
        next.proxies
            .borrow()
            .iter()
            .all(|p| p.target.window_id != "target-25")
    );
    parent.destroy();
    assert!(tabs.registered.borrow().is_empty());
}

#[test]
fn incremental_reconcile_removes_only_closed_tab_and_preserves_surviving_proxies() {
    let _apartment = Apartment::new();
    let mut parent = HiddenWindow::new();
    let aumid = remote_anchor_id("studio");
    super::super::windows::install(parent.handle(), &aumid, false).unwrap();
    let activated = Rc::new(RefCell::new(Vec::new()));
    let observed = activated.clone();
    let closed = Rc::new(RefCell::new(Vec::new()));
    let observed_close = closed.clone();
    let callbacks = PreviewCallbacks {
        activate: Rc::new(move |id, live| observed.borrow_mut().push((id, live))),
        close: Rc::new(move |id, live| observed_close.borrow_mut().push((id, live))),
    };
    let make = |id: &str, title: &str| Entry {
        window_id: id.into(),
        title: title.into(),
        application_id: "code".into(),
        aspect_size: None,
    };
    let initial = vec![
        make("win-a", "A"),
        make("win-b", "B"),
        make("win-c", "C"),
        make("win-d", "D"),
    ];
    install_group(
        parent.handle(),
        "studio",
        &aumid,
        initial,
        callbacks,
        false,
        None,
    )
    .unwrap();
    let mut data = 0;
    // SAFETY: clone the live Group from the owned hidden test parent.
    let group = unsafe {
        assert!(
            GetWindowSubclass(
                parent.handle(),
                Some(parent_proc),
                SUBCLASS_ID,
                Some(&mut data)
            )
            .as_bool()
        );
        Rc::clone(&*(data as *const Rc<Group>))
    };
    let tabs = Rc::new(TestTabs::default());
    group.populate(|| true, tabs.clone());
    let initial_hwnds: Vec<HWND> = group
        .proxies
        .borrow()
        .iter()
        .map(|p| p.hwnd.get())
        .collect();
    assert_eq!(initial_hwnds.len(), 4);
    assert_eq!(*tabs.registered.borrow(), initial_hwnds);

    // Record activation (group-scoped) and close (proxy-scoped) lifetime tokens
    // on both a tab about to leave the unmapped catalog and a surviving tab.
    // SAFETY: test-owned HWNDs on the same STA.
    unsafe {
        SendMessageW(
            initial_hwnds[1],
            WM_ACTIVATE,
            Some(WPARAM(WA_ACTIVE as usize)),
            None,
        );
        SendMessageW(
            initial_hwnds[2],
            WM_SYSCOMMAND,
            Some(WPARAM(SC_RESTORE as usize)),
            None,
        );
        SendMessageW(initial_hwnds[1], WM_CLOSE, Some(WPARAM(0)), None);
        SendMessageW(initial_hwnds[2], WM_CLOSE, Some(WPARAM(0)), None);
    }
    assert_eq!(activated.borrow().len(), 2);
    assert_eq!(closed.borrow().len(), 2);
    let activated_removed_token = activated.borrow()[0].1.clone();
    let activated_kept_token = activated.borrow()[1].1.clone();
    let close_removed_token = closed.borrow()[0].1.clone();
    let close_kept_token = closed.borrow()[1].1.clone();
    assert!(activated_removed_token.load(Ordering::Acquire));
    assert!(activated_kept_token.load(Ordering::Acquire));
    assert!(close_removed_token.load(Ordering::Acquire));
    assert!(close_kept_token.load(Ordering::Acquire));

    let attempted_before = tabs.attempted.get();

    // Removing only win-b (whether closed or transitioned from unmapped -> mapped)
    // must DeleteTab, flush Shell_TrayWnd while live, and destroy ONLY win-b,
    // without touching any surviving proxy HWND.
    group.reconcile_with(
        || true,
        tabs.clone(),
        &[
            make("win-a", "A"),
            make("win-c", "C renamed"),
            make("win-d", "D"),
        ],
    );

    assert_eq!(tabs.attempted.get(), attempted_before);
    assert_eq!(tabs.flushes_with_live_removed.get(), 1);
    assert_eq!(*tabs.removed.borrow(), [initial_hwnds[1]]);
    assert_eq!(
        *tabs.registered.borrow(),
        [initial_hwnds[0], initial_hwnds[2], initial_hwnds[3]]
    );
    // Per-proxy close token retires immediately when the card is removed, while
    // activation keeps group liveness so mapping an unmapped card does not
    // cancel its own post-first-frame focus handoff.
    assert!(!close_removed_token.load(Ordering::Acquire));
    assert!(close_kept_token.load(Ordering::Acquire));
    assert!(activated_removed_token.load(Ordering::Acquire));
    assert!(activated_kept_token.load(Ordering::Acquire));
    // SAFETY: validity-only HWND queries on this STA.
    unsafe {
        assert!(!IsWindow(Some(initial_hwnds[1])).as_bool());
        assert!(IsWindow(Some(initial_hwnds[0])).as_bool());
        assert!(IsWindow(Some(initial_hwnds[2])).as_bool());
        assert!(IsWindow(Some(initial_hwnds[3])).as_bool());
        let mut buf = [0u16; 32];
        let len =
            windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(initial_hwnds[2], &mut buf);
        assert_eq!(
            String::from_utf16(&buf[..len as usize]).unwrap(),
            "C renamed"
        );
    }

    parent.destroy();
    assert!(!activated_removed_token.load(Ordering::Acquire));
    assert!(!activated_kept_token.load(Ordering::Acquire));
    assert!(tabs.registered.borrow().is_empty());
}

#[test]
fn incremental_reconcile_appends_and_backfills_capacity_without_rebuilding_survivors() {
    let _apartment = Apartment::new();
    let mut parent = HiddenWindow::new();
    let aumid = remote_anchor_id("studio");
    super::super::windows::install(parent.handle(), &aumid, false).unwrap();
    let callbacks = PreviewCallbacks {
        activate: Rc::new(|_, _| {}),
        close: Rc::new(|_, _| {}),
    };
    let make = |id: &str| Entry {
        window_id: id.into(),
        title: id.into(),
        application_id: "code".into(),
        aspect_size: None,
    };
    install_group(
        parent.handle(),
        "studio",
        &aumid,
        vec![make("a"), make("b"), make("c")],
        callbacks,
        false,
        None,
    )
    .unwrap();
    let mut data = 0;
    // SAFETY: clone the live Group from the owned hidden test parent.
    let group = unsafe {
        assert!(
            GetWindowSubclass(
                parent.handle(),
                Some(parent_proc),
                SUBCLASS_ID,
                Some(&mut data)
            )
            .as_bool()
        );
        Rc::clone(&*(data as *const Rc<Group>))
    };
    let tabs = Rc::new(TestTabs::default());
    group.populate(|| true, tabs.clone());
    let hwnd_a = group.proxies.borrow()[0].hwnd.get();
    let hwnd_b = group.proxies.borrow()[1].hwnd.get();
    let hwnd_c = group.proxies.borrow()[2].hwnd.get();

    // New entries append without disturbing surviving proxy HWNDs.
    group.reconcile_with(
        || true,
        tabs.clone(),
        &[make("n0"), make("a"), make("b"), make("c"), make("n1")],
    );
    let ids: Vec<String> = group
        .proxies
        .borrow()
        .iter()
        .map(|p| p.target.window_id.clone())
        .collect();
    assert_eq!(ids, ["a", "b", "c", "n0", "n1"]);
    assert_eq!(group.proxies.borrow()[0].hwnd.get(), hwnd_a);
    assert_eq!(group.proxies.borrow()[1].hwnd.get(), hwnd_b);
    assert_eq!(group.proxies.borrow()[2].hwnd.get(), hwnd_c);

    // Reordering surviving entries does not recreate any proxy HWND.
    let attempted_before = tabs.attempted.get();
    group.reconcile_with(|| true, tabs.clone(), &[make("c"), make("a"), make("b")]);
    assert_eq!(tabs.attempted.get(), attempted_before);
    assert_eq!(*tabs.registered.borrow(), [hwnd_a, hwnd_b, hwnd_c]);

    // Enforce capacity = 3 and verify closing a tab backfills the freed slot
    // without disturbing surviving HWNDs.
    tabs.capacity.set(Some(3));
    group.reconcile_with(
        || true,
        tabs.clone(),
        &[make("c"), make("a"), make("b"), make("d"), make("e")],
    );
    assert_eq!(*tabs.registered.borrow(), [hwnd_a, hwnd_b, hwnd_c]);

    group.reconcile_with(
        || true,
        tabs.clone(),
        &[make("c"), make("b"), make("d"), make("e")],
    );
    let after_ids: Vec<String> = group
        .proxies
        .borrow()
        .iter()
        .map(|p| p.target.window_id.clone())
        .collect();
    assert_eq!(after_ids, ["b", "c", "d"]);
    assert_eq!(group.proxies.borrow()[0].hwnd.get(), hwnd_b);
    assert_eq!(group.proxies.borrow()[1].hwnd.get(), hwnd_c);
    assert_eq!(
        *tabs.registered.borrow(),
        group
            .proxies
            .borrow()
            .iter()
            .map(|p| p.hwnd.get())
            .collect::<Vec<_>>()
    );

    parent.destroy();
    assert!(tabs.registered.borrow().is_empty());
}

#[test]
fn launcher_artwork_decodes_rgb_and_rgba_png_thumbnails_and_rejects_mismatched_dimensions() {
    let encode = |color: png::ColorType, data: &[u8]| {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, 2, 1);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(data).unwrap();
        writer.finish().unwrap();
        out
    };
    let rgb = anyremote_session::WindowPng {
        width: 2,
        height: 1,
        png: encode(png::ColorType::Rgb, &[10, 20, 30, 40, 50, 60]),
    };
    let decoded_rgb = artwork::decode_thumbnail_png(&rgb).unwrap();
    assert_eq!((decoded_rgb.width(), decoded_rgb.height()), (2, 1));
    assert_eq!(decoded_rgb.rgba(), &[10, 20, 30, 255, 40, 50, 60, 255]);

    let rgba = anyremote_session::WindowPng {
        width: 2,
        height: 1,
        png: encode(png::ColorType::Rgba, &[1, 2, 3, 128, 0, 0, 0, 0]),
    };
    let decoded_rgba = artwork::decode_thumbnail_png(&rgba).unwrap();
    assert_eq!(decoded_rgba.rgba(), &[1, 2, 3, 128, 0, 0, 0, 0]);

    let mismatch = anyremote_session::WindowPng {
        width: 3,
        height: 1,
        png: rgb.png,
    };
    assert!(artwork::decode_thumbnail_png(&mismatch).is_err());
}

#[test]
fn unmapped_status_aggregation_and_pruning_clear_mapped_or_closed_windows() {
    let mut progress = HashMap::new();
    assert_eq!(aggregate_anchor_progress(&progress), None);

    progress.insert(
        "win-a".into(),
        TaskbarProgress {
            state: TaskbarState::Indeterminate,
            value: None,
        },
    );
    assert_eq!(
        aggregate_anchor_progress(&progress),
        Some(TaskbarProgress {
            state: TaskbarState::Indeterminate,
            value: None,
        })
    );

    progress.insert(
        "win-b".into(),
        TaskbarProgress {
            state: TaskbarState::Normal,
            value: Some(TaskbarValue {
                completed: 25,
                total: 100,
            }),
        },
    );
    progress.insert(
        "win-c".into(),
        TaskbarProgress {
            state: TaskbarState::Normal,
            value: Some(TaskbarValue {
                completed: 75,
                total: 100,
            }),
        },
    );
    assert_eq!(
        aggregate_anchor_progress(&progress),
        Some(TaskbarProgress {
            state: TaskbarState::Normal,
            value: Some(TaskbarValue {
                completed: 5_000,
                total: 10_000,
            }),
        })
    );

    progress.insert(
        "win-err".into(),
        TaskbarProgress {
            state: TaskbarState::Error,
            value: None,
        },
    );
    assert_eq!(
        aggregate_anchor_progress(&progress),
        Some(TaskbarProgress {
            state: TaskbarState::Error,
            value: Some(TaskbarValue {
                completed: 1,
                total: 1,
            }),
        })
    );

    // Pruning drops mapped/closed windows from both attention and progress maps
    // independently per Remote anchor.
    let anchor = Rc::new(RemoteAnchor {
        backend_id: "remote-a".into(),
        aumid: remote_anchor_id("remote-a"),
        hwnd: HWND::default(),
        appearance: RefCell::new(RemoteAppearance::default()),
        taskbar: RefCell::new(None),
        flashing: Cell::new(false),
        pulse_active: Cell::new(false),
        attention_windows: RefCell::new(HashSet::new()),
        unmapped_progress: RefCell::new(HashMap::new()),
    });
    ANCHORS.with_borrow_mut(|map| {
        map.insert("remote-a".into(), anchor.clone());
    });
    anchor
        .attention_windows
        .borrow_mut()
        .insert("keep-me".into());
    anchor
        .attention_windows
        .borrow_mut()
        .insert("mapped-now".into());
    set_window_progress(
        "remote-a",
        "keep-me",
        None,
        Some(TaskbarProgress {
            state: TaskbarState::Paused,
            value: Some(TaskbarValue {
                completed: 4,
                total: 10,
            }),
        }),
    );
    set_window_progress(
        "remote-a",
        "mapped-now",
        None,
        Some(TaskbarProgress {
            state: TaskbarState::Error,
            value: None,
        }),
    );
    anchor.prune_window_statuses(&[Entry {
        window_id: "keep-me".into(),
        title: "Keep".into(),
        application_id: "app".into(),
        aspect_size: None,
    }]);
    assert!(is_window_attention("remote-a", "keep-me"));
    assert!(!is_window_attention("remote-a", "mapped-now"));
    assert!(window_progress("remote-a", "keep-me").is_some());
    assert!(window_progress("remote-a", "mapped-now").is_none());
    anchor.prune_window_statuses(&[]);
    assert!(!is_window_attention("remote-a", "keep-me"));
    assert!(window_progress("remote-a", "keep-me").is_none());
    ANCHORS.with_borrow_mut(|map| {
        map.remove("remote-a");
    });
}

#[test]
fn remote_anchor_ex_style_excludes_alt_tab() {
    use windows::Win32::UI::WindowsAndMessaging::{
        WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };

    let ex = remote_anchor_ex_style();
    assert_ne!(ex.0 & WS_EX_NOACTIVATE.0, 0);
    assert_eq!(ex.0 & WS_EX_APPWINDOW.0, 0);
    assert_eq!(ex.0 & WS_EX_TOOLWINDOW.0, 0);
}

#[test]
fn remote_anchor_only_shows_for_connected_or_restricted_backends() {
    assert!(should_show_remote_anchor("online"));
    assert!(should_show_remote_anchor("restricted"));
    assert!(!should_show_remote_anchor("connecting"));
    assert!(!should_show_remote_anchor("offline"));
}

#[test]
fn proxy_window_size_preserves_window_aspect_ratio_within_bounds() {
    assert_eq!(fit_proxy_window_size(None), (640, 400));
    assert_eq!(fit_proxy_window_size(Some((1920, 1080))), (640, 360));
    assert_eq!(fit_proxy_window_size(Some((1000, 1000))), (480, 480));
    assert_eq!(fit_proxy_window_size(Some((900, 1600))), (270, 480));
}

#[test]
fn preview_removal_pulses_anchor_only_when_unmapped_window_leaves_online_windowed_list() {
    let mapped = HashSet::from(["mapped-win".to_owned()]);
    let hidden_unmapped = RemovedPreview {
        window_id: "music-win".into(),
        closed_by_preview_card: false,
        activated_by_preview_card: false,
    };
    let became_mapped = RemovedPreview {
        window_id: "mapped-win".into(),
        closed_by_preview_card: false,
        activated_by_preview_card: false,
    };
    let closed_from_card = RemovedPreview {
        window_id: "closed-win".into(),
        closed_by_preview_card: true,
        activated_by_preview_card: false,
    };
    let activated_from_card = RemovedPreview {
        window_id: "clicked-win".into(),
        closed_by_preview_card: false,
        activated_by_preview_card: true,
    };

    // Unmapped window minimized/hid to tray while online & windowed -> pulse once.
    assert!(should_pulse_on_preview_removal(
        true,
        std::slice::from_ref(&hidden_unmapped),
        &mapped,
    ));
    // Entering Full Desktop mode or going offline/restricted -> do NOT pulse.
    assert!(!should_pulse_on_preview_removal(
        false,
        std::slice::from_ref(&hidden_unmapped),
        &mapped,
    ));
    // Window left preview list because it was mapped locally, closed via `×`,
    // or activated directly from the preview card -> do NOT pulse.
    assert!(!should_pulse_on_preview_removal(
        true,
        &[became_mapped, closed_from_card, activated_from_card],
        &mapped,
    ));
    // No removals -> do NOT pulse.
    assert!(!should_pulse_on_preview_removal(true, &[], &mapped));
}

#[test]
fn cold_proxy_additions_flush_shell_before_admission() {
    let _apartment = Apartment::new();
    let mut parent = HiddenWindow::new();
    artwork::clear_cache();

    let callbacks = PreviewCallbacks {
        activate: Rc::new(|_, _| {}),
        close: Rc::new(|_, _| {}),
    };
    let aumid = remote_anchor_id("cold-flush-test");
    let make = |id: &str, title: &str| Entry {
        window_id: id.into(),
        title: title.into(),
        application_id: "code".into(),
        aspect_size: None,
    };
    install_group(
        parent.handle(),
        "cold-flush-test",
        &aumid,
        Vec::new(),
        callbacks,
        false,
        None,
    )
    .unwrap();
    let mut data = 0;
    // SAFETY: clone the group from the owned hidden parent on this STA.
    let group = unsafe {
        assert!(
            GetWindowSubclass(
                parent.handle(),
                Some(parent_proc),
                SUBCLASS_ID,
                Some(&mut data)
            )
            .as_bool()
        );
        Rc::clone(&*(data as *const Rc<Group>))
    };

    struct FlushOrderTabs {
        group: Rc<Group>,
        added: RefCell<Vec<HWND>>,
        flushes: Cell<usize>,
        saw_all_added_before_admission: Cell<bool>,
    }
    impl Tabs for FlushOrderTabs {
        fn add(&self, hwnd: HWND) -> Result<()> {
            self.added.borrow_mut().push(hwnd);
            Ok(())
        }
        fn remove(&self, hwnd: HWND) {
            self.added.borrow_mut().retain(|old| *old != hwnd);
        }
        fn flush_shell(&self) {
            self.flushes.set(self.flushes.get() + 1);
            let proxies = self.group.proxies.borrow();
            if proxies.len() == 2
                && proxies
                    .iter()
                    .all(|p| !p.target.alive.load(Ordering::Acquire))
            {
                self.saw_all_added_before_admission.set(true);
            }
        }
    }

    let tabs = Rc::new(FlushOrderTabs {
        group: group.clone(),
        added: RefCell::new(Vec::new()),
        flushes: Cell::new(0),
        saw_all_added_before_admission: Cell::new(false),
    });

    // Adding two cold proxies with empty ARTWORK_CACHE must still flush Explorer
    // BEFORE marking proxies alive / admitting them for cold icon reads.
    group.reconcile_with(
        || true,
        tabs.clone(),
        &[make("cold-1", "First"), make("cold-2", "Second")],
    );
    assert_eq!(tabs.flushes.get(), 1);
    assert!(tabs.saw_all_added_before_admission.get());
    assert!(
        group
            .proxies
            .borrow()
            .iter()
            .all(|p| p.target.alive.load(Ordering::Acquire))
    );

    // Updating titles in-place with no adds/removals does not issue extra flushes.
    group.reconcile_with(
        || true,
        tabs.clone(),
        &[make("cold-1", "First updated"), make("cold-2", "Second")],
    );
    assert_eq!(tabs.flushes.get(), 1);

    parent.destroy();
}

#[test]
fn desktop_retained_windows_suppresses_duplicate_taskbar_preview_tabs() {
    use crate::model::{
        Application, Backend, Capabilities, Directory, RemoteAppearanceView, RemoteCommands,
        RemoteWindow, TrayCatalogState,
    };

    let make_win = |id: &str, title: &str| RemoteWindow {
        id: id.into(),
        application_id: "app-1".into(),
        title: title.into(),
        subtitle: String::new(),
        opening: false,
        auto_map_ignored: None,
        progress: None,
        thumbnail: None,
        aspect_size: None,
    };
    let directory = Directory {
        revision: 1,
        mode: "live".into(),
        backends: vec![Backend {
            id: "r1".into(),
            name: "Host".into(),
            hostname: "host".into(),
            description: String::new(),
            status: "online".into(),
            latency_ms: Some(10),
            appearance: RemoteAppearanceView::default(),
            commands: RemoteCommands::default(),
            tray_state: TrayCatalogState::Ready,
            exchange: None,
            microphone: None,
            session_audio: None,
            session_microphone: None,
            compatibility: None,
        }],
        applications: vec![Application {
            id: "app-1".into(),
            backend_id: "r1".into(),
            name: "Editor".into(),
            kind: "app".into(),
            icon_url: None,
            capabilities: Capabilities {
                media: false,
                progress: false,
            },
        }],
        windows: vec![
            make_win("w-retained", "Suspended Window"),
            make_win("w-unmapped", "Unmapped Window"),
        ],
        displays: Vec::new(),
        tray_icons: Vec::new(),
        media_sessions: Vec::new(),
        mappings: Vec::new(),
        desktop_retained_windows: vec!["w-retained".into()],
    };

    let entries = entries_for_backend(&directory, "r1");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].window_id, "w-unmapped");
}
