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
}

#[test]
fn taskbar_projection_waits_for_explorer_and_retries_only_on_button_creation() {
    let attempts = Rc::new(RefCell::new(Vec::new()));
    let observed = attempts.clone();
    let watch = ShellWatch {
        created_message: 1,
        ready: Cell::new(false),
        refreshing: Cell::new(false),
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
fn hidden_previews_route_activation_ignore_close_and_follow_parent_lifetime() {
    let _apartment = Apartment::new();
    let mut parent = HiddenWindow::new();
    super::super::windows::install(parent.handle(), super::super::LIBRARY_ID, false).unwrap();
    let activated = Rc::new(RefCell::new(Vec::new()));
    let captured = activated.clone();
    let callback: Activate = Rc::new(move |window_id, alive| {
        captured.borrow_mut().push((window_id, alive));
    });
    install_group(
        parent.handle(),
        vec![
            Entry {
                window_id: "editor-window".into(),
                title: "Editor".into(),
                application_id: "code".into(),
            },
            Entry {
                window_id: "music-window".into(),
                title: "Music".into(),
                application_id: "music".into(),
            },
        ],
        callback,
        false,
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
    let proxies: Vec<_> = group.proxies.iter().map(|proxy| proxy.hwnd.get()).collect();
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
            // every proxy must share the launcher's explicit window identity.
            let store: IPropertyStore = SHGetPropertyStoreForWindow(*hwnd).unwrap();
            assert_eq!(
                store.GetValue(&PKEY_AppUserModel_ID).unwrap().to_string(),
                super::super::LIBRARY_ID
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

    // SAFETY: close messages are sent only to our hidden owned proxies. They
    // must remain launch entries, with no callback or destruction side effect.
    unsafe {
        for hwnd in &proxies {
            SendMessageW(*hwnd, WM_CLOSE, None, None);
            assert!(IsWindow(Some(*hwnd)).as_bool());
            SendMessageW(*hwnd, WM_SYSCOMMAND, Some(WPARAM(SC_CLOSE as usize)), None);
            assert!(IsWindow(Some(*hwnd)).as_bool());
        }
    }
    assert_eq!(activated.borrow().len(), 2);
    assert!(group.alive.load(Ordering::Acquire));

    let entries = group.entries.borrow().clone();
    install_group(parent.handle(), entries.clone(), Rc::new(|_, _| {}), false).unwrap();
    assert!(group.alive.load(Ordering::Acquire));
    let mut updated = entries;
    updated[0].title = "Renamed editor".into();
    install_group(parent.handle(), updated.clone(), Rc::new(|_, _| {}), false).unwrap();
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
    install_group(parent.handle(), updated, Rc::new(|_, _| {}), false).unwrap();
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
            .iter()
            .all(|proxy| proxy.hwnd.get().is_invalid())
    );
    // SAFETY: IsWindow accepts stale HWND values solely to query their validity.
    unsafe {
        assert!(proxies.iter().all(|hwnd| !IsWindow(Some(*hwnd)).as_bool()));
    }
}
