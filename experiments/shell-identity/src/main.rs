#![windows_subsystem = "windows"]
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    io::Write,
    mem::size_of,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Foundation::{TypedEventHandler, Uri},
    Storage::Streams::{DataReader, IRandomAccessStreamReference, RandomAccessStreamReference},
    UI::{Shell::*, WindowId},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{
            Com::{StructuredStorage::*, *},
            LibraryLoader::*,
            WinRT::*,
        },
        UI::{
            Shell::{PropertiesSystem::*, *},
            WindowsAndMessaging::*,
        },
    },
    core::{GUID, HRESULT, HSTRING, Interface, w},
};

fn window_id(hwnd: HWND) -> windows::core::Result<WindowId> {
    unsafe {
        let module = LoadLibraryW(w!("windows.ui.dll"))?;
        let proc = GetProcAddress(module, windows::core::s!("GetWindowIdFromWindow"))
            .ok_or_else(windows::core::Error::from_thread)?;
        let call: unsafe extern "system" fn(HWND, *mut WindowId) -> HRESULT =
            std::mem::transmute(proc);
        let mut id = WindowId::default();
        let result = call(hwnd, &mut id).ok();
        let _ = FreeLibrary(module);
        result?;
        Ok(id)
    }
}

const APP_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};
const CONTROL: u32 = WM_APP + 23;
thread_local! { static FIX: RefCell<Option<Fixture>> = const { RefCell::new(None) }; }
static LOG: OnceLock<Mutex<std::fs::File>> = OnceLock::new();
static IMAGE_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
static IMAGE_REQUESTED: AtomicBool = AtomicBool::new(false);

fn capture_thumbnail(image: IRandomAccessStreamReference) {
    // Experimental diagnostic only: copying one Edge JPEG passed, but a reliable
    // source/observer completion handshake and callback ordering remain unverified.
    let image = match windows::core::AgileReference::new(&image) {
        Ok(image) => image,
        Err(error) => {
            log(json!({"kind":"thumbnail_copy", "ok":false, "error":error.to_string()}));
            return;
        }
    };
    if IMAGE_REQUESTED.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(move || {
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe {
                    RoUninitialize();
                }
            }
        }
        let result = (|| -> Result<usize> {
            unsafe {
                RoInitialize(RO_INIT_MULTITHREADED)?;
            }
            let _apartment = Apartment;
            let image = image.resolve()?;
            let stream = image.OpenReadAsync()?.join()?;
            let length = stream.Size()?;
            ensure!(
                length <= 16 * 1024 * 1024,
                "thumbnail exceeds diagnostic bound"
            );
            let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
            let loaded = reader.LoadAsync(length as u32)?.join()?;
            ensure!(u64::from(loaded) == length, "incomplete thumbnail");
            let mut bytes = vec![0; length as usize];
            reader.ReadBytes(&mut bytes)?;
            std::fs::write(
                IMAGE_DIR.get().unwrap().join("observed-thumbnail.bin"),
                &bytes,
            )?;
            Ok(bytes.len())
        })();
        log(
            json!({"kind":"thumbnail_copy", "ok":result.is_ok(),"bytes":result.as_ref().ok(),"error":result.err().map(|e|format!("{e:#}"))}),
        );
    });
}
struct Fixture {
    taskbar: ITaskbarList3,
    windows: Vec<HWND>,
    tabs: Vec<WindowTabManager>,
    tab_items: Vec<WindowTab>,
}

fn log(value: Value) {
    if let Some(file) = LOG.get() {
        let _ = writeln!(file.lock().unwrap(), "{value}");
    }
}

fn tab_snapshot(hwnd: HWND) -> Value {
    let mut stage = "window_id";
    let mut attempt = || -> windows::core::Result<Value> {
        let id = window_id(hwnd)?;
        stage = "get_for_window";
        let manager = WindowTabManager::GetForWindow(id)?;
        stage = "tabs";
        let tabs = manager.Tabs()?;
        stage = "size";
        let count = tabs.Size()?;
        let mut names = Vec::new();
        let mut icons = Vec::new();
        for i in 0..count {
            stage = "get_at";
            let tab = tabs.GetAt(i)?;
            stage = "title";
            names.push(tab.Title()?.to_string());
            icons.push(match tab.Icon(){Ok(icon)=>json!({"present":true,"direct_stream_interface":icon.cast::<IRandomAccessStreamReference>().is_ok()}),Err(_)=>json!({"present":false})});
        }
        Ok(json!({"ok":true,"count":names.len(),"titles":names,"icons":icons}))
    };
    let result = attempt();
    result.unwrap_or_else(|e| json!({"ok":false,"stage":stage,"vector_iid":format!("{:?}",windows_collections::IVector::<WindowTab>::IID),"hresult":format!("0x{:08x}", e.code().0 as u32),"error":e.to_string()}))
}

fn subscribe_tabs(
    manager: &WindowTabManager,
    hwnd: HWND,
    observe_only: bool,
) -> windows::core::Result<[i64; 3]> {
    let raw = hwnd.0 as usize;
    let switch=manager.TabSwitchRequested(&TypedEventHandler::<
        WindowTabManager,
        WindowTabSwitchRequestedEventArgs,
    >::new(move |sender, args| {
        if let (Some(sender), Some(args)) = (sender.as_ref(), args.as_ref()) {
            let tab = args.Tab()?;
            let title = tab.Title()?;
            if !observe_only {sender.SetActiveTab(&tab)?;
            unsafe {
                let _ = SetWindowTextW(
                    HWND(raw as *mut _),
                    &HSTRING::from(format!("AnyRemote identity - selected {title}")),
                );
            }
            }
            log(json!({"kind":"tab_switch_requested","hwnd":raw,"observer":observe_only,"title":title.to_string()}));
        }
        Ok(())
    }))?;
    let close=manager.TabCloseRequested(&TypedEventHandler::<
        WindowTabManager,
        WindowTabCloseRequestedEventArgs,
    >::new(move |sender, args| {
        if let (Some(sender), Some(args)) = (sender.as_ref(), args.as_ref()) {
            let tab = args.Tab()?;
            let title = tab.Title()?;
            let tabs = sender.Tabs()?;
            let mut index = 0;
            if !observe_only && tabs.IndexOf(&tab, &mut index)? {
                tabs.RemoveAt(index)?;
            }
            log(json!({"kind":"tab_close_requested","hwnd":raw,"observer":observe_only,"title":title.to_string()}));
        }
        Ok(())
    }))?;
    let thumbnail=manager.TabThumbnailRequested(&TypedEventHandler::<WindowTabManager,WindowTabThumbnailRequestedEventArgs>::new(move |_,args|{
        if let Some(args)=args.as_ref(){let size=args.RequestedSize()?;
            if !observe_only && let Some(dir)=IMAGE_DIR.get(){
                let uri=Uri::CreateUri(&HSTRING::from(format!("file:///{}",dir.join("thumbnail.bmp").to_string_lossy().replace('\\',"/"))))?;
                args.SetImage(&RandomAccessStreamReference::CreateFromUri(&uri)?)?;
                args.Tab()?.ReportThumbnailAvailable()?;
            }
            log(json!({"kind":"tab_thumbnail_requested","hwnd":raw,"observer":observe_only,"title":args.Tab()?.Title()?.to_string(),"width":size.Width,"height":size.Height,"composited_on_window":args.IsCompositedOnWindow()?,"image_available":args.Image().is_ok()}));
            if observe_only && let Ok(image) = args.Image() { capture_thumbnail(image); }
        } Ok(())
    }))?;
    Ok([switch, close, thumbnail])
}

unsafe fn property(hwnd: HWND, value: Option<&str>) -> Result<String> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd)?;
        if let Some(value) = value {
            let value = PROPVARIANT::from(value);
            store.SetValue(&APP_ID, &value)?;
        }
        let value = store.GetValue(&APP_ID)?;
        let mut text = [0u16; 256];
        PropVariantToString(&value, &mut text)?;
        Ok(String::from_utf16_lossy(
            &text[..text.iter().position(|x| *x == 0).unwrap_or(text.len())],
        ))
    }
}

unsafe fn overlay(hwnd: HWND, color: usize) -> Result<()> {
    unsafe {
        let taskbar = FIX.with_borrow(|f| f.as_ref().unwrap().taskbar.clone());
        let icon = if color == 0 {
            HICON::default()
        } else {
            let bgra: Vec<u8> = (0..16 * 16)
                .flat_map(|_| match color {
                    1 => [0, 0, 255, 255],
                    2 => [0, 230, 0, 255],
                    _ => [255, 60, 0, 255],
                })
                .collect();
            let mask = CreateBitmap(16, 16, 1, 1, None);
            let color = CreateBitmap(16, 16, 1, 32, Some(bgra.as_ptr().cast()));
            let icon = CreateIconIndirect(&ICONINFO {
                fIcon: true.into(),
                hbmMask: mask,
                hbmColor: color,
                ..Default::default()
            })?;
            let _ = DeleteObject(mask.into());
            let _ = DeleteObject(color.into());
            icon
        };
        let result = taskbar.SetOverlayIcon(hwnd, icon, w!("AnyRemote overlay fixture"));
        let handle = icon.0 as usize;
        let destroyed = if icon.is_invalid() {
            false
        } else {
            DestroyIcon(icon).is_ok()
        };
        log(
            json!({"kind":"overlay","hwnd":hwnd.0 as usize,"color":color,"handle":handle,"original_destroyed":destroyed,"ok":result.is_ok(),"error":result.as_ref().err().map(ToString::to_string)}),
        );
        result?;
        Ok(())
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == RegisterWindowMessageW(w!("TaskbarButtonCreated")) {
            log(json!({"kind":"taskbar_ready","hwnd":hwnd.0 as usize}));
        }
        if msg == RegisterWindowMessageW(w!("SHELLHOOK")) {
            log(json!({"kind":"shellhook","event":wp.0,"target":lp.0}));
        }
        if msg == CONTROL || msg == WM_COMMAND {
            let id = wp.0 & 0xffff;
            let result = match id {
                1..=3 => overlay(hwnd, id),
                4 => overlay(hwnd, 0),
                5 | 6 => {
                    let flags = if id == 5 {
                        FLASHW_TRAY | FLASHW_TIMERNOFG
                    } else {
                        FLASHW_STOP
                    };
                    let previous_active = FlashWindowEx(&FLASHWINFO {
                        cbSize: size_of::<FLASHWINFO>() as u32,
                        hwnd,
                        dwFlags: flags,
                        uCount: 3,
                        dwTimeout: 0,
                    });
                    log(
                        json!({"kind":"flash","hwnd":hwnd.0 as usize,"flags":flags.0,"previous_active":previous_active.as_bool()}),
                    );
                    Ok(())
                }
                7 => {
                    log(
                        json!({"kind":"own_tabs","hwnd":hwnd.0 as usize,"tabs":tab_snapshot(hwnd)}),
                    );
                    Ok(())
                }
                8 => {
                    let _ = DestroyWindow(hwnd);
                    Ok(())
                }
                9 => (|| -> Result<()> {
                    let manager = WindowTabManager::GetForWindow(window_id(hwnd)?)?;
                    let tabs = manager.Tabs()?;
                    let first = tabs.GetAt(0)?;
                    first.SetTitle(&HSTRING::from("Alpha renamed"))?;
                    tabs.MoveTab(&first, 2)?;
                    log(
                        json!({"kind":"tabs_changed","hwnd":hwnd.0 as usize,"tabs":tab_snapshot(hwnd)}),
                    );
                    Ok(())
                })(),
                10 => (|| -> Result<()> {
                    let manager = WindowTabManager::GetForWindow(window_id(hwnd)?)?;
                    manager.Tabs()?.RemoveAt(1)?;
                    log(
                        json!({"kind":"tabs_removed","hwnd":hwnd.0 as usize,"tabs":tab_snapshot(hwnd)}),
                    );
                    Ok(())
                })(),
                _ => Ok(()),
            };
            if let Err(e) = result {
                log(json!({"kind":"error","error":e.to_string()}));
            }
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            let _ = DeregisterShellHookWindow(hwnd);
            if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
                let _ = store.SetValue(&APP_ID, &PROPVARIANT::default());
            }
            let empty = FIX.with_borrow_mut(|f| {
                let f = f.as_mut().unwrap();
                f.windows.retain(|w| *w != hwnd);
                f.windows.is_empty()
            });
            if empty {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

fn fixture(out: String) -> Result<()> {
    let image_dir = std::path::Path::new(&out).parent().unwrap().to_path_buf();
    let mut bmp = vec![0u8; 54 + 160 * 90 * 4];
    bmp[0..2].copy_from_slice(b"BM");
    let len = bmp.len() as u32;
    bmp[2..6].copy_from_slice(&len.to_le_bytes());
    bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
    bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
    bmp[18..22].copy_from_slice(&160i32.to_le_bytes());
    bmp[22..26].copy_from_slice(&90i32.to_le_bytes());
    bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
    bmp[28..30].copy_from_slice(&32u16.to_le_bytes());
    for pixel in bmp[54..].as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&[200, 60, 30, 255]);
    }
    std::fs::write(image_dir.join("thumbnail.bmp"), bmp)?;
    let _ = IMAGE_DIR.set(image_dir);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)?;
    let _ = LOG.set(Mutex::new(file));
    unsafe {
        SetCurrentProcessExplicitAppUserModelID(w!("AnyRemote.Identity.ProcessDefault"))?;
        let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        taskbar.HrInit()?;
        FIX.with_borrow_mut(|f| {
            *f = Some(Fixture {
                taskbar,
                windows: vec![],
                tabs: vec![],
                tab_items: vec![],
            })
        });
        let instance = GetModuleHandleW(None)?;
        let class = w!("AnyRemoteShellIdentityProbe");
        ensure!(
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hIcon: LoadIconW(None, IDI_APPLICATION)?,
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as *mut _),
                ..Default::default()
            }) != 0,
            "RegisterClassW"
        );
        for (i, group) in ["RemoteA", "RemoteA", "RemoteB"].iter().enumerate() {
            let title = HSTRING::from(format!("AnyRemote identity {} - {}", i + 1, group));
            let hwnd = CreateWindowExW(
                WS_EX_APPWINDOW,
                class,
                &title,
                WS_OVERLAPPEDWINDOW,
                70 + i as i32 * 70,
                80 + i as i32 * 50,
                560,
                320,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let id = format!("AnyRemote.Identity.{group}");
            let readback = property(hwnd, Some(&id))?;
            FIX.with_borrow_mut(|f| f.as_mut().unwrap().windows.push(hwnd));
            for (j, label) in [
                "Red overlay",
                "Green overlay",
                "Blue overlay",
                "Clear overlay",
                "Flash taskbar",
                "Stop flash",
                "Read own tabs",
            ]
            .iter()
            .enumerate()
            {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("BUTTON"),
                    &HSTRING::from(*label),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                    15 + (j % 3) as i32 * 165,
                    20 + (j / 3) as i32 * 60,
                    155,
                    45,
                    Some(hwnd),
                    Some(HMENU((j + 1) as *mut _)),
                    Some(instance.into()),
                    None,
                )?;
            }
            let manager_result = (|| -> windows::core::Result<WindowTabManager> {
                let manager = WindowTabManager::GetForWindow(window_id(hwnd)?)?;
                for name in ["Alpha", "Beta", "Gamma"] {
                    let tab = WindowTab::new()?;
                    tab.SetTitle(&HSTRING::from(name))?;
                    tab.SetIcon(&WindowTabIcon::CreateFromFontGlyph(
                        &HSTRING::from("\u{e8a5}"),
                        &HSTRING::from("Segoe MDL2 Assets"),
                    )?)?;
                    manager.Tabs()?.Append(&tab)?;
                    FIX.with_borrow_mut(|f| f.as_mut().unwrap().tab_items.push(tab));
                }
                manager.SetActiveTab(&manager.Tabs()?.GetAt(1)?)?;
                subscribe_tabs(&manager, hwnd, false)?;
                Ok(manager)
            })();
            let tabs_error = manager_result.as_ref().err().map(ToString::to_string);
            if let Ok(manager) = manager_result {
                FIX.with_borrow_mut(|f| f.as_mut().unwrap().tabs.push(manager));
            }
            let _ = RegisterShellHookWindow(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            log(
                json!({"kind":"window","index":i,"hwnd":hwnd.0 as usize,"window_id":window_id(hwnd).ok().map(|v|v.Value),"pid":std::process::id(),"app_id":readback,"supported":WindowTabManager::IsSupported().ok(),"tear_out_supported":WindowTabManager::IsTabTearOutSupported().ok(),"tabs":tab_snapshot(hwnd),"tabs_error":tabs_error}),
            );
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        FIX.with_borrow_mut(|f| *f = None);
    }
    Ok(())
}

fn main() {
    let result = run();
    if let Err(error) = result {
        eprintln!("{error:?}");
        std::process::exit(1);
    }
}
unsafe extern "system" fn observer_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}
fn run() -> Result<()> {
    unsafe {
        RoInitialize(RO_INIT_SINGLETHREADED)?;
    }
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("watch") => unsafe {
            let source = HWND(args[2].parse::<usize>()? as *mut _);
            let _ = IMAGE_DIR.set(std::path::Path::new(&args[3]).parent().unwrap().to_owned());
            let _ = LOG.set(Mutex::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&args[3])?,
            ));
            let manager = WindowTabManager::GetForWindow(window_id(source)?)?;
            let subscriptions = subscribe_tabs(&manager, source, true)?;
            let instance = GetModuleHandleW(None)?;
            let class = w!("AnyRemoteIdentityObserver");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(observer_wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                w!("Hidden identity observer"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance.into()),
                None,
            )?;
            log(
                json!({"kind":"watch_ready","pid":std::process::id(),"observer_hwnd":hwnd.0 as usize,"source":source.0 as usize,"tabs":tab_snapshot(source)}),
            );
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            manager.RemoveTabSwitchRequested(subscriptions[0])?;
            manager.RemoveTabCloseRequested(subscriptions[1])?;
            manager.RemoveTabThumbnailRequested(subscriptions[2])?;
        },
        Some("select") => unsafe {
            let hwnd = HWND(args[2].parse::<usize>()? as *mut _);
            let mut class = [0u16; 80];
            let count = GetClassNameW(hwnd, &mut class);
            ensure!(
                String::from_utf16_lossy(&class[..count as usize]) == "AnyRemoteShellIdentityProbe",
                "select is restricted to fixture"
            );
            let manager = WindowTabManager::GetForWindow(window_id(hwnd)?)?;
            manager.SetActiveTab(&manager.Tabs()?.GetAt(args[3].parse()?)?)?;
        },
        Some("tab-lifetime") => unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Hidden tab lifetime fixture"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )?;
            let manager = WindowTabManager::GetForWindow(window_id(hwnd)?)?;
            let tab = WindowTab::new()?;
            tab.SetTitle(&HSTRING::from("Retained"))?;
            manager.Tabs()?.Append(&tab)?;
            let retained = tab_snapshot(hwnd);
            drop(tab);
            let released = tab_snapshot(hwnd);
            std::fs::write(
                &args[2],
                serde_json::to_vec_pretty(
                    &json!({"retained":retained,"released":released,"count_after_release":manager.Tabs()?.Size()?}),
                )?,
            )?;
            DestroyWindow(hwnd)?;
        },
        Some("fixture") => fixture(args[2].clone())?,
        Some("query") => {
            let hwnd = HWND(args[2].parse::<usize>()? as *mut _);
            let value = json!({"hwnd":hwnd.0 as usize,"observer_pid":std::process::id(),"app_id":unsafe{property(hwnd,None)}.ok(),"supported":WindowTabManager::IsSupported().ok(),"tabs":tab_snapshot(hwnd)});
            std::fs::write(&args[3], serde_json::to_vec_pretty(&value)?)?;
        }
        Some("control") => unsafe {
            let hwnd = HWND(args[2].parse::<usize>()? as *mut _);
            let command = args[3].parse::<usize>()?;
            let mut class = [0u16; 80];
            let count = GetClassNameW(hwnd, &mut class);
            if command == 8
                && String::from_utf16_lossy(&class[..count as usize]) == "AnyRemoteIdentityObserver"
            {
                PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))?;
                return Ok(());
            }
            ensure!(
                String::from_utf16_lossy(&class[..count as usize]) == "AnyRemoteShellIdentityProbe",
                "only owned fixture class accepted"
            );
            ensure!(
                SendMessageTimeoutW(
                    hwnd,
                    CONTROL,
                    WPARAM(command),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    5000,
                    None
                )
                .0 != 0,
                "fixture timed out"
            );
        },
        _ => anyhow::bail!("fixture LOG | query HWND OUTPUT | control HWND COMMAND"),
    }
    unsafe {
        RoUninitialize();
    }
    Ok(())
}
