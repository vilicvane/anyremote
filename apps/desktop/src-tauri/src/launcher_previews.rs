//! One taskbar launch entry per discovered top-level window. These hidden HWNDs
//! never become mapped windows and never represent the target's internal tabs.
use crate::{host::Host, icons, model::Directory, preview_bitmap::Bitmap};
use std::{
    cell::Cell,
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
            DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP,
            DwmSetIconicLivePreviewBitmap, DwmSetIconicThumbnail, DwmSetWindowAttribute,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            LibraryLoader::GetModuleHandleW,
        },
        UI::{
            Shell::{
                DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass,
                TaskbarList,
            },
            WindowsAndMessaging::{
                CREATESTRUCTW, CS_NOCLOSE, CreateIcon, CreateWindowExW, DefWindowProcW,
                DestroyIcon, DestroyWindow, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, HICON,
                ICON_BIG, ICON_SMALL, IsWindowVisible, RegisterClassW, RegisterWindowMessageW,
                SC_CLOSE, SendMessageW, SetWindowLongPtrW, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE,
                WM_DWMSENDICONICLIVEPREVIEWBITMAP, WM_DWMSENDICONICTHUMBNAIL, WM_NCCREATE,
                WM_NCDESTROY, WM_SETICON, WM_SYSCOMMAND, WNDCLASSW, WS_CAPTION, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::{BOOL, Error, PCWSTR, Result, w},
};

const SUBCLASS_ID: usize = 0x4154;
const CLASS_NAME: PCWSTR = w!("AnyRemote.LauncherPreview");
type Activate = Rc<dyn Fn(String, Arc<AtomicBool>)>;

struct Entry {
    window_id: String,
    title: String,
    application_id: String,
}

fn entries(directory: &Directory) -> Vec<Entry> {
    directory
        .windows
        .iter()
        .filter_map(|window| {
            directory.validate_open(&window.id).ok()?;
            let app = directory
                .applications
                .iter()
                .find(|app| app.id == window.application_id)?;
            Some(Entry {
                window_id: window.id.clone(),
                title: format!("{} · {}", app.name, window.title),
                application_id: app.id.clone(),
            })
        })
        .collect()
}

struct Icon(HICON);

impl Icon {
    fn from_image(image: &tauri::image::Image<'_>) -> Result<Self> {
        let width = image.width() as usize;
        let height = image.height() as usize;
        let mut bgra = Vec::with_capacity(image.rgba().len());
        for p in image.rgba().as_chunks::<4>().0 {
            let premultiply = |c: u8| ((u16::from(c) * u16::from(p[3]) + 127) / 255) as u8;
            bgra.extend_from_slice(&[
                premultiply(p[2]),
                premultiply(p[1]),
                premultiply(p[0]),
                p[3],
            ]);
        }
        let mask = vec![0u8; width.div_ceil(16) * 2 * height];
        // SAFETY: embedded RGBA icons have validated dimensions; both buffers
        // cover every pixel and are copied by CreateIcon.
        unsafe {
            CreateIcon(
                None,
                width as i32,
                height as i32,
                1,
                32,
                mask.as_ptr(),
                bgra.as_ptr(),
            )
            .map(Self)
        }
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: this icon is exclusively owned, and outlives its proxy HWND.
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}

struct Target {
    parent: HWND,
    preview_requested: Cell<bool>,
    entry: Entry,
    icon: Icon,
    alive: Arc<AtomicBool>,
    activate: Activate,
}

struct Proxy {
    hwnd: Cell<HWND>,
}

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
    parent: HWND,
    taskbar: ITaskbarList3,
    created_message: u32,
    proxies: Vec<Proxy>,
    alive: Arc<AtomicBool>,
}

impl Group {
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
            eprintln!("Launcher taskbar previews ready: {}", self.proxies.len());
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

pub(super) fn install(window: &WebviewWindow) -> std::result::Result<(), String> {
    let app = window.app_handle().clone();
    let directory = app.state::<Host>().snapshot()?;
    let activate: Activate = Rc::new(move |window_id, alive| {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) = crate::host::open_taskbar_window(app, window_id, &alive).await {
                eprintln!("Cannot open taskbar target: {error}");
            }
        });
    });
    install_group(
        window.hwnd().map_err(|e| e.to_string())?,
        entries(&directory),
        activate,
    )
    .map_err(|e| format!("无法创建任务栏窗口预览：{e}"))
}

fn install_group(parent: HWND, entries: Vec<Entry>, activate: Activate) -> Result<()> {
    // SAFETY: this function runs on the parent HWND's COM/UI thread. Every raw
    // reference is owned by its HWND/subclass and removed at WM_NCDESTROY.
    unsafe {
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
        let created_message = RegisterWindowMessageW(w!("TaskbarButtonCreated"));
        if created_message == 0 {
            return Err(Error::from_thread());
        }
        let alive = Arc::new(AtomicBool::new(true));
        let mut group = Group {
            parent,
            taskbar,
            created_message,
            proxies: Vec::new(),
            alive: alive.clone(),
        };
        for entry in entries {
            let title: Vec<u16> = entry.title.encode_utf16().chain(Some(0)).collect();
            let target = Rc::new(Target {
                parent,
                preview_requested: Cell::new(false),
                icon: Icon::from_image(&icons::application(&entry.application_id))?,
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
            });
            // RegisterTab relates HWNDs, but every window in an explicitly
            // identified application must also carry that application's AppID.
            super::windows::install(hwnd, super::LIBRARY_ID, false)?;
            for size in [ICON_SMALL, ICON_BIG] {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(size as usize)),
                    Some(LPARAM(target.icon.0.0 as isize)),
                );
            }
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
        let data = Box::into_raw(Box::new(Rc::new(group)));
        if !SetWindowSubclass(parent, Some(parent_proc), SUBCLASS_ID, data as usize).as_bool() {
            drop(Box::from_raw(data));
            return Err(Error::new(
                E_FAIL,
                "Cannot install launcher taskbar previews",
            ));
        }
        Ok(())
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
    if message == group.created_message
        && let Err(error) = group.register()
    {
        eprintln!("Cannot register launcher previews: {error}");
    }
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
                if !target.preview_requested.replace(true) {
                    eprintln!("Launcher preview requested: {}", target.entry.window_id);
                }
                let thumbnail = message == WM_DWMSENDICONICTHUMBNAIL;
                let bounds = if thumbnail {
                    Ok((((long.0 >> 16) & 0xffff) as u32, (long.0 & 0xffff) as u32))
                } else {
                    preview_bounds(hwnd, target.parent)
                };
                let result = bounds
                    .and_then(|(width, height)| {
                        Bitmap::from_icon(
                            &icons::application(&target.entry.application_id),
                            width,
                            height,
                        )
                    })
                    .and_then(|bitmap| {
                        if thumbnail {
                            DwmSetIconicThumbnail(hwnd, bitmap.handle(), 0)
                        } else {
                            DwmSetIconicLivePreviewBitmap(hwnd, bitmap.handle(), None, 0)
                        }
                    });
                if let Err(error) = result {
                    eprintln!("Cannot render launcher preview: {error}");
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
