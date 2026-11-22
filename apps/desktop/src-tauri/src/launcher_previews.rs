//! One taskbar launch entry per discovered top-level window. These hidden HWNDs
//! never become mapped windows and never represent the target's internal tabs.
use super::windows::Icon;
use crate::{host::Host, icons, model::Directory, preview_bitmap::Bitmap};
use anyremote_session::{WindowAsset, WindowAssetKind};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tauri::{Manager, WebviewWindow};
use windows::{
    Win32::{
        Foundation::{
            E_FAIL, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM,
        },
        Graphics::Dwm::{
            DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP, DwmInvalidateIconicBitmaps,
            DwmSetIconicLivePreviewBitmap, DwmSetIconicThumbnail, DwmSetWindowAttribute,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{
            Shell::{
                DefSubclassProc, GetWindowSubclass, ITaskbarList3, RemoveWindowSubclass,
                SetWindowSubclass, TaskbarList,
            },
            WindowsAndMessaging::{
                CREATESTRUCTW, CS_NOCLOSE, CreateWindowExW, DefWindowProcW, DestroyWindow,
                GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, IsWindowVisible, RegisterClassW,
                RegisterWindowMessageW, SC_CLOSE, SetWindowLongPtrW, SetWindowTextW, WA_INACTIVE,
                WM_ACTIVATE, WM_CLOSE, WM_DWMSENDICONICLIVEPREVIEWBITMAP,
                WM_DWMSENDICONICTHUMBNAIL, WM_GETICON, WM_NCCREATE, WM_NCDESTROY, WM_SYSCOMMAND,
                WNDCLASSW, WS_CAPTION, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::{BOOL, Error, PCWSTR, Result, w},
};

const SUBCLASS_ID: usize = 0x4154;
const SHELL_WATCH_ID: usize = 0x4155;
const CLASS_NAME: PCWSTR = w!("AnyRemote.LauncherPreview");
type Activate = Rc<dyn Fn(String, Arc<AtomicBool>)>;

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    window_id: String,
    title: String,
    application_id: String,
}

fn entries(directory: &Directory) -> Vec<Entry> {
    let online: HashSet<_> = directory
        .backends
        .iter()
        .filter(|backend| backend.status == "online")
        .map(|backend| backend.id.as_str())
        .collect();
    let apps: HashMap<_, _> = directory
        .applications
        .iter()
        .filter(|app| online.contains(app.backend_id.as_str()))
        .map(|app| (app.id.as_str(), app))
        .collect();
    directory
        .windows
        .iter()
        .filter_map(|window| {
            let app = apps.get(window.application_id.as_str())?;
            Some(Entry {
                window_id: window.id.clone(),
                title: format!("{} · {}", app.name, window.title),
                application_id: app.id.clone(),
            })
        })
        .collect()
}

struct Target {
    parent: HWND,
    preview_requested: Cell<bool>,
    entry: Entry,
    icon: Icon,
    remote: Option<RemoteArtwork>,
    alive: Arc<AtomicBool>,
    activate: Activate,
}

struct Proxy {
    hwnd: Cell<HWND>,
    target: Rc<Target>,
}

#[path = "launcher_artwork.rs"]
mod artwork;
pub(super) use artwork::invalidate;
use artwork::{Reader, RemoteArtwork};

impl Drop for Proxy {
    fn drop(&mut self) {
        let hwnd = self.hwnd.replace(HWND::default());
        if !hwnd.is_invalid() {
            // SAFETY: proxy creation and destruction occur on the owning UI thread.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

struct Group {
    entries: RefCell<Vec<Entry>>,
    parent: HWND,
    taskbar: ITaskbarList3,
    proxies: Vec<Proxy>,
    alive: Arc<AtomicBool>,
}

impl Group {
    /// Preserve the tab HWND and pending clicks when a source document or its
    /// app label changes. Only membership/order changes need new proxies.
    fn refresh_titles(&self, entries: &[Entry]) -> Result<bool> {
        {
            let current = self.entries.borrow();
            if current.len() != entries.len()
                || !current.iter().zip(entries).all(|(a, b)| {
                    a.window_id == b.window_id && a.application_id == b.application_id
                })
            {
                return Ok(false);
            }
        }
        for (index, entry) in entries.iter().enumerate() {
            if !self.alive.load(Ordering::Acquire) {
                break;
            }
            if self.entries.borrow()[index].title != entry.title {
                let title: Vec<_> = entry.title.encode_utf16().chain(Some(0)).collect();
                // SAFETY: this UI-thread group owns the HWND. The UTF-16 slice
                // covers the synchronous call and no RefCell borrow spans it.
                unsafe {
                    SetWindowTextW(self.proxies[index].hwnd.get(), PCWSTR(title.as_ptr()))?;
                }
                self.entries.borrow_mut()[index]
                    .title
                    .clone_from(&entry.title);
            }
        }
        Ok(true)
    }

    fn can_register(&self) -> bool {
        // SAFETY: a live group owns its parent until WM_NCDESTROY; a hidden
        // launcher has no taskbar button even if an old notification is queued.
        self.alive.load(Ordering::Acquire) && unsafe { IsWindowVisible(self.parent).as_bool() }
    }

    fn register(&self) -> Result<()> {
        for (index, proxy) in self.proxies.iter().enumerate() {
            if !self.can_register() {
                return Ok(());
            }
            // SAFETY: both HWNDs belong to this UI thread. Replay on every
            // TaskbarButtonCreated, including a newly started Explorer.
            unsafe {
                // Hiding the launcher removes its button, but the tab relation
                // can survive. RegisterTab rejects that duplicate with E_FAIL.
                // Remove the old relation before binding to the current button;
                // a restarted Explorer may already have forgotten it.
                let _ = self.taskbar.UnregisterTab(proxy.hwnd.get());
                if !self.can_register() {
                    return Ok(());
                }
                self.taskbar
                    .RegisterTab(proxy.hwnd.get(), self.parent)
                    .map_err(|error| {
                        Error::new(
                            error.code(),
                            format!(
                                "RegisterTab failed for preview {} of {}: {error}",
                                index + 1,
                                self.proxies.len()
                            ),
                        )
                    })?;
                if !self.can_register() {
                    return Ok(());
                }
                self.taskbar
                    .SetTabOrder(proxy.hwnd.get(), HWND::default())
                    .map_err(|error| {
                        Error::new(
                            error.code(),
                            format!(
                                "SetTabOrder failed for preview {} of {}: {error}",
                                index + 1,
                                self.proxies.len()
                            ),
                        )
                    })?;
            }
        }
        if self.can_register() {
            diagnostic!("Launcher taskbar previews ready: {}", self.proxies.len());
        }
        Ok(())
    }

    fn stop(&self) {
        if !self.alive.swap(false, Ordering::AcqRel) {
            return;
        }
        for proxy in &self.proxies {
            let hwnd = proxy.hwnd.replace(HWND::default());
            // SAFETY: unregister before destroying each owned proxy. No Rust
            // borrow or lock crosses these potentially reentrant Win32 calls.
            unsafe {
                let _ = self.taskbar.UnregisterTab(hwnd);
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ShellWatch {
    created_message: u32,
    ready: Cell<bool>,
    refreshing: Cell<bool>,
    project: Box<dyn Fn(HWND, bool) -> std::result::Result<(), String>>,
}

impl ShellWatch {
    fn update(&self, parent: HWND, button_created: bool) {
        if (!button_created && !self.ready.get()) || self.refreshing.replace(true) {
            return;
        }
        let result = (self.project)(parent, button_created);
        self.refreshing.set(false);
        self.ready.set(result.is_ok());
        if let Err(error) = result {
            diagnostic!("Launcher taskbar previews unavailable: {error}");
        }
    }
}

/// The launcher is initially hidden. Only TaskbarButtonCreated establishes
/// that this HWND actually has an Explorer button on its desktop.
pub(super) fn watch(window: &WebviewWindow) -> std::result::Result<(), String> {
    let app = window.app_handle().clone();
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;
    let activation_app = app.clone();
    let reader = Reader::new(app.clone());
    let activate: Activate = Rc::new(move |window_id, alive| {
        let app = activation_app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) = crate::host::open_taskbar_window(app, window_id, &alive).await {
                diagnostic!("Cannot open taskbar target: {error}");
            }
        });
    });
    // SAFETY: setup runs on the launcher's owning thread, before it is shown.
    unsafe {
        if GetWindowSubclass(hwnd, Some(shell_proc), SHELL_WATCH_ID, None).as_bool() {
            return Ok(());
        }
        let created_message = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        if created_message == 0 {
            return Err(Error::from_thread().to_string());
        }
        let watch = Rc::new(ShellWatch {
            created_message,
            ready: Cell::new(false),
            refreshing: Cell::new(false),
            project: Box::new(move |parent, replay| {
                let directory = app.state::<Host>().snapshot()?;
                let reader = (directory.mode == "remote").then(|| reader.clone());
                install_group(
                    parent,
                    entries(&directory),
                    activate.clone(),
                    replay,
                    reader,
                )
                .map_err(|e| e.to_string())
            }),
        });
        let data = Rc::into_raw(watch);
        if !SetWindowSubclass(hwnd, Some(shell_proc), SHELL_WATCH_ID, data as usize).as_bool() {
            drop(Rc::from_raw(data));
            return Err("Cannot monitor the launcher taskbar button".into());
        }
        Ok(())
    }
}

pub(super) fn refresh(window: &WebviewWindow) -> std::result::Result<(), String> {
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;
    let mut data = 0;
    // SAFETY: the subclass owns a strong count. Retain another across COM calls
    // that can synchronously reenter User32 and destroy the parent window.
    unsafe {
        if GetWindowSubclass(hwnd, Some(shell_proc), SHELL_WATCH_ID, Some(&mut data)).as_bool() {
            let ptr = data as *const ShellWatch;
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr).update(hwnd, false);
        }
    }
    Ok(())
}

unsafe extern "system" fn shell_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: watch installs one strong count on this HWND. Borrow a separate
    // count while updating, since the Shell can pump messages during COM calls.
    unsafe {
        let ptr = data as *const ShellWatch;
        if message == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(shell_proc), id);
            drop(Rc::from_raw(ptr));
        } else if message == (*ptr).created_message {
            Rc::increment_strong_count(ptr);
            Rc::from_raw(ptr).update(hwnd, true);
        }
        DefSubclassProc(hwnd, message, word, long)
    }
}

fn install_group(
    parent: HWND,
    entries: Vec<Entry>,
    activate: Activate,
    replay: bool,
    reader: Option<Reader>,
) -> Result<()> {
    // SAFETY: this function runs on the parent HWND's COM/UI thread. Every raw
    // reference is owned by its HWND/subclass and removed at WM_NCDESTROY.
    unsafe {
        // Compare the current projection on the owning UI thread. Lifetime
        // tokens cancel pending clicks before retiring the previous proxies.
        let mut data = 0;
        if GetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, Some(&mut data)).as_bool() {
            let old = Rc::clone(&*(data as *const Rc<Group>));
            if old.refresh_titles(&entries)? {
                if replay {
                    old.register()?;
                }
                return Ok(());
            }
            if !RemoveWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID).as_bool() {
                return Err(Error::new(E_FAIL, "Cannot replace launcher previews"));
            }
            let old = Box::from_raw(data as *mut Rc<Group>);
            old.stop();
        }
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_NOCLOSE,
            lpfnWndProc: Some(proxy_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        taskbar.HrInit()?;
        let alive = Arc::new(AtomicBool::new(true));
        let mut group = Group {
            entries: RefCell::new(entries.clone()),
            parent,
            taskbar,
            proxies: Vec::new(),
            alive: alive.clone(),
        };
        for entry in entries {
            let title: Vec<u16> = entry.title.encode_utf16().chain(Some(0)).collect();
            let target = Rc::new(Target {
                parent,
                preview_requested: Cell::new(false),
                icon: Icon::from_image(&icons::application(&entry.application_id))?,
                remote: reader.clone().map(RemoteArtwork::new),
                entry,
                alive: alive.clone(),
                activate: activate.clone(),
            });
            // WM_NCCREATE clones this Rc into window-owned storage. The local
            // owner covers creation failure without ambiguous raw-pointer cleanup.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CLASS_NAME,
                PCWSTR(title.as_ptr()),
                WS_POPUP | WS_CAPTION,
                0,
                0,
                640,
                400,
                None,
                None,
                Some(instance.into()),
                Some((&target as *const Rc<Target>).cast()),
            )?;
            group.proxies.push(Proxy {
                hwnd: Cell::new(hwnd),
                target: target.clone(),
            });
            // RegisterTab relates HWNDs, but every window in an explicitly
            // identified application must also carry that application's AppID.
            super::windows::install(hwnd, super::LIBRARY_ID, false)?;
            target.icon.set_on(hwnd);
            let yes = BOOL(1);
            for attribute in [DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP] {
                DwmSetWindowAttribute(
                    hwnd,
                    attribute,
                    (&yes as *const BOOL).cast(),
                    size_of::<BOOL>() as u32,
                )?;
            }
        }
        let group = Rc::new(group);
        let data = Box::into_raw(Box::new(group.clone()));
        if !SetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, data as usize).as_bool() {
            drop(Box::from_raw(data));
            return Err(Error::new(
                E_FAIL,
                "Cannot install launcher taskbar previews",
            ));
        }
        // The taskbar button may already exist when discovery changes.
        group.register()
    }
}

unsafe extern "system" fn parent_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: this subclass owns the Rc until WM_NCDESTROY. Clone to survive
    // synchronous reentry while registering or unregistering taskbar entries.
    let group = unsafe { Rc::clone(&*(data as *const Rc<Group>)) };
    if message == WM_NCDESTROY {
        group.stop();
        // SAFETY: remove the exact subclass before releasing its owning Rc.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(parent_proc), SUBCLASS_ID);
            drop(Box::from_raw(data as *mut Rc<Group>));
        }
    }
    // SAFETY: continue the original parent's message chain unchanged.
    unsafe { DefSubclassProc(hwnd, message, word, long) }
}

unsafe extern "system" fn proxy_proc(
    hwnd: HWND,
    message: u32,
    word: WPARAM,
    long: LPARAM,
) -> LRESULT {
    // SAFETY: creation passes a live Rc<Target>; subsequent messages retrieve
    // the window-owned clone. WM_NCDESTROY clears the slot before releasing it.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(long.0 as *const CREATESTRUCTW);
            let target = Rc::clone(&*(create.lpCreateParams as *const Rc<Target>));
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                Box::into_raw(Box::new(target)) as isize,
            );
        }
        let data = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Rc<Target>;
        if data.is_null() {
            return DefWindowProcW(hwnd, message, word, long);
        }
        let target = Rc::clone(&*data);
        match message {
            WM_GETICON => {
                if let Some(remote) = &target.remote {
                    remote.request(&target, WindowAssetKind::Icon);
                }
            }
            WM_ACTIVATE if word.0 & 0xffff != WA_INACTIVE as usize => {
                if target.alive.load(Ordering::Acquire) {
                    (target.activate)(target.entry.window_id.clone(), target.alive.clone());
                }
                return LRESULT(0);
            }
            // These are launch entries; closing one must never close a remote
            // application or destroy its independent mapped window.
            WM_CLOSE => return LRESULT(0),
            WM_SYSCOMMAND if word.0 & 0xfff0 == SC_CLOSE as usize => return LRESULT(0),
            WM_DWMSENDICONICTHUMBNAIL | WM_DWMSENDICONICLIVEPREVIEWBITMAP => {
                if let Some(remote) = &target.remote {
                    remote.request(&target, WindowAssetKind::Icon);
                    remote.request(&target, WindowAssetKind::Thumbnail);
                }
                if !target.preview_requested.replace(true) {
                    diagnostic!("Launcher preview requested: {}", target.entry.window_id);
                }
                let thumbnail = message == WM_DWMSENDICONICTHUMBNAIL;
                let bounds = if thumbnail {
                    Ok((((long.0 >> 16) & 0xffff) as u32, (long.0 & 0xffff) as u32))
                } else {
                    preview_bounds(hwnd, target.parent)
                };
                let result = bounds
                    .and_then(|(width, height)| {
                        if let Some(remote) = &target.remote {
                            if let Some(bitmap) = remote.thumbnail(width, height)? {
                                return Ok(bitmap);
                            }
                            if let Some(image) = remote.icon_image() {
                                return Bitmap::from_icon(&image, width, height).map(Rc::new);
                            }
                        }
                        Bitmap::from_icon(
                            &icons::application(&target.entry.application_id),
                            width,
                            height,
                        )
                        .map(Rc::new)
                    })
                    .and_then(|bitmap| {
                        if thumbnail {
                            DwmSetIconicThumbnail(hwnd, bitmap.handle(), 0)
                        } else {
                            DwmSetIconicLivePreviewBitmap(hwnd, bitmap.handle(), None, 0)
                        }
                    });
                if let Err(error) = result {
                    diagnostic!("Cannot render launcher preview: {error}");
                }
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(data));
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, word, long)
    }
}

fn preview_bounds(proxy: HWND, parent: HWND) -> Result<(u32, u32)> {
    let mut proxy_rect = RECT::default();
    let mut parent_rect = RECT::default();
    // SAFETY: DWM requests are dispatched synchronously on the owning UI thread.
    // Fit within both client areas, including a resized or DPI-scaled launcher.
    unsafe {
        GetClientRect(proxy, &mut proxy_rect)?;
        GetClientRect(parent, &mut parent_rect)?;
    }
    Ok((
        proxy_rect.right.min(parent_rect.right).max(0) as u32,
        proxy_rect.bottom.min(parent_rect.bottom).max(0) as u32,
    ))
}

#[cfg(test)]
#[path = "launcher_previews_tests.rs"]
mod tests;
