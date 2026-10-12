use crate::{
    bitmap::{Image, fixture_image, legacy_iconic_thumbnail_size},
    model::Snapshot,
    *,
};
use std::{
    cell::RefCell,
    collections::HashSet,
    io::{BufRead, Write},
    sync::{Arc, Mutex},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{Com::*, LibraryLoader::*, Threading::*},
        UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
    },
    core::{BOOL, w},
};

struct Tab {
    hwnd: HWND,
    source: u64,
    index: usize,
    thumbnail: Option<Image>,
    peek: Option<Image>,
    offset: Option<[i32; 2]>,
}
struct App {
    taskbar: ITaskbarList3,
    parent: HWND,
    tabs: Vec<Tab>,
    mirror: bool,
    generation: u32,
    ready: bool,
    active: usize,
    pending: HashSet<(u64, &'static str)>,
    dpi: u32,
    font: NativeFont,
}

struct NativeFont(HFONT);

enum CommandEffect {
    None,
    ActivateParent,
}

impl Drop for NativeFont {
    fn drop(&mut self) {
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

struct DpiScope(DPI_AWARENESS_CONTEXT);

impl Drop for DpiScope {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

fn pixels(value: i32, dpi: u32) -> i32 {
    ((i64::from(value) * i64::from(dpi) + 48) / 96) as i32
}

/// Observe the calling thread as well as the HWND: an existing PMv2 window does
/// not prove that a later API call is made in the same DPI awareness context.
unsafe fn dwm_diagnostics(hwnd: HWND) -> serde_json::Value {
    unsafe {
        let thread = GetThreadDpiAwarenessContext();
        let process = GetDpiAwarenessContextForProcess(GetCurrentProcess());
        let window = GetWindowDpiAwarenessContext(hwnd);
        let describe = |context: DPI_AWARENESS_CONTEXT| {
            serde_json::json!({
                "raw":context.0 as isize,
                "awareness":GetAwarenessFromDpiAwarenessContext(context).0,
                "pmv2":AreDpiAwarenessContextsEqual(context,DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).as_bool(),
                "unaware":AreDpiAwarenessContextsEqual(context,DPI_AWARENESS_CONTEXT_UNAWARE).as_bool()
            })
        };
        let composition = DwmIsCompositionEnabled();
        let mut bounds = RECT::default();
        let rect = GetWindowRect(hwnd, &mut bounds);
        serde_json::json!({
            "thread_id":GetCurrentThreadId(),
            "thread_context":describe(thread),
            "process_context":describe(process),
            "window_context":describe(window),
            "window_dpi":GetDpiForWindow(hwnd),
            "system_dpi":GetDpiForSystem(),
            "process_system_dpi":GetSystemDpiForProcess(GetCurrentProcess()),
            "composition_enabled":composition.as_ref().ok().map(|value|value.as_bool()),
            "composition_hr":composition.err().map_or(0,|error|error.code().0),
            "rect":rect.as_ref().ok().map(|_|[bounds.left,bounds.top,bounds.right,bounds.bottom]),
            "rect_hr":rect.err().map_or(0,|error|error.code().0),
            "visible":IsWindowVisible(hwnd).as_bool()
        })
    }
}

unsafe fn invalidate_iconic(hwnd: HWND, reason: &str) -> windows::core::Result<()> {
    unsafe {
        let diagnostic = dwm_diagnostics(hwnd);
        let result = DwmInvalidateIconicBitmaps(hwnd);
        log(serde_json::json!({
            "kind":"iconic_invalidate", "tab":hwnd.0 as usize, "reason":reason,
            "hr":result.as_ref().err().map_or(0,|error|error.code().0),
            "diagnostic":diagnostic
        }));
        result
    }
}

fn native_font(dpi: u32) -> anyhow::Result<NativeFont> {
    let font = unsafe {
        CreateFontW(
            -pixels(16, dpi),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(DEFAULT_PITCH.0 | FF_DONTCARE.0),
            w!("Segoe UI"),
        )
    };
    anyhow::ensure!(!font.is_invalid(), "CreateFontW");
    Ok(NativeFont(font))
}

fn apply_dpi(hwnd: HWND, dpi: u32, suggested: Option<RECT>) -> anyhow::Result<()> {
    let font = native_font(dpi)?;
    let handle = font.0;
    let previous = APP.with(|cell| {
        cell.borrow_mut().as_mut().map(|app| {
            app.dpi = dpi;
            std::mem::replace(&mut app.font, font)
        })
    });
    if previous.is_none() {
        return Ok(());
    }
    unsafe {
        // Release APP's borrow before APIs which can synchronously dispatch paint
        // or size messages. Keep the old font alive until every child switches.
        for index in 0..3 {
            if let Ok(button) = GetDlgItem(Some(hwnd), 101 + index) {
                SendMessageW(
                    button,
                    WM_SETFONT,
                    Some(WPARAM(handle.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
        if let Some(bounds) = suggested {
            SetWindowPos(
                hwnd,
                None,
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        for index in 0..3 {
            if let Ok(button) = GetDlgItem(Some(hwnd), 101 + index) {
                SetWindowPos(
                    button,
                    None,
                    pixels(12 + index * 175, dpi),
                    pixels(215, dpi),
                    pixels(160, dpi),
                    pixels(28, dpi),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
            }
        }
        let tabs = APP.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|app| app.tabs.iter().map(|tab| tab.hwnd).collect::<Vec<_>>())
                .unwrap_or_default()
        });
        for tab in tabs {
            invalidate_iconic(tab, "dpi")?;
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
    log(
        serde_json::json!({"kind":"dpi","hwnd":hwnd.0 as usize,"dpi":dpi,"font_height":-pixels(16,dpi)}),
    );
    drop(previous);
    Ok(())
}
thread_local! {static APP:RefCell<Option<App>>=const{RefCell::new(None)};}
static INCOMING: std::sync::OnceLock<Arc<Mutex<Option<Snapshot>>>> = std::sync::OnceLock::new();

fn emit(value: serde_json::Value) {
    println!("{value}");
    let _ = std::io::stdout().flush();
}
unsafe fn create_proxy(index: usize, title: &str) -> anyhow::Result<HWND> {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("AnyRemote.TabProxy"),
            text(&wide(title)),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            -32000,
            -32000,
            10,
            10,
            None,
            None,
            Some(GetModuleHandleW(None)?.into()),
            Some((index + 1) as *const _),
        )?;
        let yes = BOOL(1);
        for attribute in [DWMWA_FORCE_ICONIC_REPRESENTATION, DWMWA_HAS_ICONIC_BITMAP] {
            DwmSetWindowAttribute(
                hwnd,
                attribute,
                (&yes as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            )?;
        }
        log(
            serde_json::json!({"kind":"proxy_created","tab":hwnd.0 as usize,"diagnostic":dwm_diagnostics(hwnd)}),
        );
        Ok(hwnd)
    }
}
impl App {
    unsafe fn command(&mut self, message: u32, word: WPARAM) -> anyhow::Result<CommandEffect> {
        unsafe {
            let mut effect = CommandEffect::None;
            match message {
                PUBLISH => self.publish()?,
                REORDER if self.mirror => emit(serde_json::json!({"kind":"reorder"})),
                REORDER if self.tabs.len() > 1 => {
                    self.taskbar
                        .SetTabOrder(self.tabs.last().unwrap().hwnd, self.tabs[0].hwnd)?;
                    self.tabs.rotate_right(1);
                    log(serde_json::json!({"kind":"oracle_reorder"}));
                }
                CHANGE if self.mirror => emit(serde_json::json!({"kind":"change"})),
                CHANGE => {
                    self.generation += 1;
                    for tab in &self.tabs {
                        let title = format!(
                            "Remote tab {} - generation {}",
                            tab.index + 1,
                            self.generation
                        );
                        SetWindowTextW(tab.hwnd, text(&wide(&title)))?;
                        invalidate_iconic(tab.hwnd, "change")?;
                    }
                    log(serde_json::json!({"kind":"changed","generation":self.generation}));
                }
                MINIMIZE => emit(serde_json::json!({"kind":"minimize"})),
                ACTIVATE | LOCAL_ACTION => {
                    let Some(tab) = self.tabs.iter().find(|tab| tab.index == word.0) else {
                        return Ok(CommandEffect::None);
                    };
                    let close = message == LOCAL_ACTION;
                    if self.mirror {
                        emit(
                            serde_json::json!({"kind":if close{"close"}else{"activate"},"source":tab.source}),
                        );
                    } else if close {
                        let hwnd = tab.hwnd;
                        self.taskbar.UnregisterTab(hwnd)?;
                        self.tabs.retain(|tab| tab.hwnd != hwnd);
                        DestroyWindow(hwnd)?;
                        log(
                            serde_json::json!({"kind":"source_close","tab":hwnd.0 as usize,"remaining":self.tabs.len()}),
                        );
                    } else {
                        self.active = tab.index;
                        self.taskbar.SetTabActive(tab.hwnd, self.parent, 0)?;
                        log(
                            serde_json::json!({"kind":"source_activate","tab":tab.hwnd.0 as usize,"index":tab.index}),
                        );
                    }
                    if !close {
                        // Activate synchronously after releasing APP's borrow.
                        // Queueing RESTORE gives the invisible proxy another
                        // message turn in the foreground.
                        effect = CommandEffect::ActivateParent;
                    }
                }
                UPDATE_SNAPSHOT if self.ready => {
                    let snapshot = INCOMING.get().unwrap().lock().unwrap().take();
                    if let Some(snapshot) = snapshot {
                        self.snapshot(snapshot)?;
                    }
                }
                _ => {}
            }
            let _ = InvalidateRect(Some(self.parent), None, true);
            Ok(effect)
        }
    }

    unsafe fn publish(&mut self) -> anyhow::Result<()> {
        unsafe {
            if !self.tabs.is_empty() {
                return Ok(());
            }
            for i in 0..3 {
                let title = format!("Remote tab {} - generation {}", i + 1, self.generation);
                let h = create_proxy(i, &title)?;
                let result = self.taskbar.RegisterTab(h, self.parent);
                log(
                    serde_json::json!({"kind":"oracle_register","tab":h.0 as usize,"index":i,"title":title,"ok":result.is_ok()}),
                );
                result?;
                self.taskbar.SetTabOrder(h, HWND::default())?;
                self.tabs.push(Tab {
                    hwnd: h,
                    source: h.0 as u64,
                    index: i,
                    thumbnail: None,
                    peek: None,
                    offset: None,
                });
            }
            self.taskbar
                .SetTabActive(self.tabs[0].hwnd, self.parent, 0)?;
            log(
                serde_json::json!({"kind":"published","parent":self.parent.0 as usize,"tabs":self.tabs.iter().map(|t|t.hwnd.0 as usize).collect::<Vec<_>>()}),
            );
            let _ = InvalidateRect(Some(self.parent), None, true);
            Ok(())
        }
    }
    unsafe fn snapshot(&mut self, snapshot: Snapshot) -> anyhow::Result<()> {
        unsafe {
            anyhow::ensure!(snapshot.complete, "mirror requires complete membership");
            self.pending.clear();
            let old_order: Vec<_> = self.tabs.iter().map(|t| t.source).collect();
            let new_order: Vec<_> = snapshot.tabs.iter().map(|t| t.source).collect();
            let gone: Vec<_> = self
                .tabs
                .iter()
                .filter(|t| !snapshot.tabs.iter().any(|s| s.source == t.source))
                .map(|t| t.hwnd)
                .collect();
            for h in gone {
                self.taskbar.UnregisterTab(h)?;
                self.tabs.retain(|t| t.hwnd != h);
                DestroyWindow(h)?;
            }
            for s in &snapshot.tabs {
                if !self.tabs.iter().any(|t| t.source == s.source) {
                    let index = self.tabs.iter().map(|t| t.index).max().map_or(0, |i| i + 1);
                    let h = create_proxy(index, &s.title)?;
                    self.taskbar.RegisterTab(h, self.parent)?;
                    self.tabs.push(Tab {
                        hwnd: h,
                        source: s.source,
                        index,
                        thumbnail: None,
                        peek: None,
                        offset: None,
                    });
                }
                let t = self.tabs.iter_mut().find(|t| t.source == s.source).unwrap();
                SetWindowTextW(t.hwnd, text(&wide(&s.title)))?;
                let changed =
                    t.thumbnail != s.thumbnail || t.peek != s.peek || t.offset != s.peek_offset;
                t.thumbnail = s.thumbnail.clone();
                t.peek = s.peek.clone();
                t.offset = s.peek_offset;
                if changed {
                    invalidate_iconic(t.hwnd, "snapshot")?;
                }
            }
            if old_order != new_order {
                self.tabs
                    .sort_by_key(|t| new_order.iter().position(|id| *id == t.source).unwrap());
                for t in &self.tabs {
                    self.taskbar.SetTabOrder(t.hwnd, HWND::default())?;
                }
            }
            if let Some(t) = self.tabs.iter().find(|t| Some(t.source) == snapshot.active)
                && (self.active != t.index || old_order.is_empty())
            {
                self.active = t.index;
                self.taskbar.SetTabActive(t.hwnd, self.parent, 0)?;
            }
            let _ = InvalidateRect(Some(self.parent), None, true);
            emit(
                serde_json::json!({"kind":"presented","tabs":self.tabs.iter().map(|t|serde_json::json!({"source":t.source,"local":t.hwnd.0 as usize})).collect::<Vec<_>>(),"active":snapshot.active}),
            );
            Ok(())
        }
    }
    unsafe fn image(&mut self, hwnd: HWND, peek: bool, long: LPARAM) -> anyhow::Result<()> {
        unsafe {
            let Some(t) = self.tabs.iter().find(|t| t.hwnd == hwnd) else {
                return Ok(());
            };
            let kind = if peek { "peek" } else { "thumbnail" };
            let image = if self.mirror {
                if peek {
                    t.peek.clone().or_else(|| t.thumbnail.clone())
                } else {
                    t.thumbnail.clone()
                }
            } else {
                Some(fixture_image(
                    t.index,
                    self.generation,
                    if peek {
                        pixels(360, self.dpi).min(1024)
                    } else {
                        ((long.0 >> 16) & 0xffff).clamp(1, 1024) as i32
                    },
                    if peek {
                        pixels(220, self.dpi).min(768)
                    } else {
                        (long.0 & 0xffff).clamp(1, 768) as i32
                    },
                ))
            };
            if let Some(mut image) = image {
                let mut size_policy = None;
                if !peek {
                    let requested = [((long.0 >> 16) & 0xffff) as i32, (long.0 & 0xffff) as i32];
                    let system_dpi = GetDpiForSystem();
                    let mut area = RECT::default();
                    SystemParametersInfoW(
                        SPI_GETWORKAREA,
                        0,
                        Some((&mut area as *mut RECT).cast()),
                        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                    )?;
                    let work_area = [area.right - area.left, area.bottom - area.top];
                    let target = legacy_iconic_thumbnail_size(
                        [image.width, image.height],
                        requested,
                        system_dpi,
                        work_area,
                    )?;
                    size_policy = Some(serde_json::json!({
                        "kind":"controlled_legacy_proxy", "system_dpi":system_dpi,
                        "work_area":work_area, "requested":requested,
                        "source":[image.width,image.height], "submitted":target
                    }));
                    image = resize(&image, target[0], target[1])?;
                }
                let bitmap = image.bitmap()?;
                let offset = POINT {
                    x: t.offset.map_or(pixels(12, self.dpi), |p| p[0]),
                    y: t.offset.map_or(pixels(40, self.dpi), |p| p[1]),
                };
                let diagnostic = dwm_diagnostics(hwnd);
                let result = if peek {
                    DwmSetIconicLivePreviewBitmap(hwnd, bitmap.0, Some(&offset), 0)
                } else {
                    DwmSetIconicThumbnail(hwnd, bitmap.0, 0)
                };
                log(
                    serde_json::json!({"kind":if self.mirror{"mirror_image"}else{"oracle_image"},"tab":hwnd.0 as usize,"image_kind":kind,"width":image.width,"height":image.height,"generation":self.generation,"hr":result.as_ref().err().map_or(0,|e|e.code().0),"message_lparam":long.0,"message_width":(long.0>>16)&0xffff,"message_height":long.0&0xffff,"diagnostic":diagnostic,"size_policy":size_policy}),
                );
                // Bitmap is destroyed here, after the real DWM call and interception.
            }
            if self.mirror && self.pending.insert((t.source, kind)) {
                emit(serde_json::json!({"kind":kind,"source":t.source}));
            }
            Ok(())
        }
    }
}
fn resize(image: &Image, w: i32, h: i32) -> anyhow::Result<Image> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    if image.width == w && image.height == h {
        return Ok(image.clone());
    }
    let original = image.pixels()?;
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let from = ((y * image.height / h * image.width + x * image.width / w) * 4) as usize;
            let to = ((y * w + x) * 4) as usize;
            out[to..to + 4].copy_from_slice(&original[from..from + 4]);
        }
    }
    Ok(Image {
        width: w,
        height: h,
        bgra: STANDARD.encode(out),
    })
}
unsafe extern "system" fn proxy(hwnd: HWND, message: u32, word: WPARAM, long: LPARAM) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let s = &*(long.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, s.lpCreateParams as isize);
        }
        let index = GetWindowLongPtrW(hwnd, GWLP_USERDATA).saturating_sub(1) as usize;
        match message {
            WM_DWMSENDICONICTHUMBNAIL | WM_DWMSENDICONICLIVEPREVIEWBITMAP => {
                APP.with(|cell| {
                    if let Some(a) = cell.borrow_mut().as_mut()
                        && let Err(e) =
                            a.image(hwnd, message == WM_DWMSENDICONICLIVEPREVIEWBITMAP, long)
                    {
                        log(serde_json::json!({"kind":"error","error":e.to_string()}));
                    }
                });
                return LRESULT(0);
            }
            WM_ACTIVATE if matches!(word.0 & 0xffff, value if value == WA_ACTIVE as usize || value == WA_CLICKACTIVE as usize) =>
            {
                let parent = APP.with(|cell| cell.borrow().as_ref().map(|app| app.parent));
                if let Some(parent) = parent {
                    // Acknowledge only after the parent's model and original Shell call finish.
                    // Drop the RefCell borrow before synchronous same-thread dispatch.
                    SendMessageW(parent, ACTIVATE, Some(WPARAM(index)), Some(LPARAM(0)));
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                let parent = APP.with(|cell| cell.borrow().as_ref().map(|app| app.parent));
                if let Some(parent) = parent {
                    SendMessageW(parent, LOCAL_ACTION, Some(WPARAM(index)), Some(LPARAM(1)));
                }
                return LRESULT(0);
            }
            WM_SYSCOMMAND if word.0 & 0xfff0 != SC_CLOSE as usize => {
                let parent = APP.with(|cell| cell.borrow().as_ref().map(|app| app.parent));
                if let Some(parent) = parent {
                    return SendMessageW(parent, message, Some(word), Some(long));
                }
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, word, long)
    }
}

unsafe fn activate_parent(hwnd: HWND) {
    unsafe {
        let foreground_before = GetForegroundWindow();
        let was_minimized = IsIconic(hwnd).as_bool();
        let was_maximized = IsZoomed(hwnd).as_bool();
        if was_minimized {
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            let restore_maximized = GetWindowPlacement(hwnd, &mut placement).is_ok()
                && placement.flags & WPF_RESTORETOMAXIMIZED != WINDOWPLACEMENT_FLAGS(0);
            let _ = ShowWindow(
                hwnd,
                if restore_maximized {
                    SW_SHOWMAXIMIZED
                } else {
                    SW_RESTORE
                },
            );
        }
        let accepted = SetForegroundWindow(hwnd).as_bool();
        let foreground_after = GetForegroundWindow();
        log(serde_json::json!({
            "kind":"parent_activation", "hwnd":hwnd.0 as usize,
            "was_minimized":was_minimized, "minimized":IsIconic(hwnd).as_bool(),
            "was_maximized":was_maximized, "maximized":IsZoomed(hwnd).as_bool(),
            "accepted":accepted,
            "foreground_before":foreground_before.0 as usize,
            "foreground_after":foreground_after.0 as usize,
            "active":foreground_after == hwnd,
        }));
    }
}

unsafe extern "system" fn parent(hwnd: HWND, message: u32, word: WPARAM, long: LPARAM) -> LRESULT {
    unsafe {
        if message == RegisterWindowMessageW(w!("TaskbarButtonCreated")) {
            APP.with(|cell| {
                if let Some(a) = cell.borrow_mut().as_mut() {
                    a.ready = true;
                    if a.mirror {
                        let _ = PostMessageW(Some(hwnd), UPDATE_SNAPSHOT, WPARAM(0), LPARAM(0));
                    }
                }
            });
            log(serde_json::json!({"kind":"taskbar_created","hwnd":hwnd.0 as usize}));
            return LRESULT(0);
        }
        if message == WM_PAINT {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            // The evidence and the rendered label use this same observation.
            // Do not infer a painted inactive frame from WM_ACTIVATE alone.
            let foreground = GetForegroundWindow();
            let active = foreground == hwnd;
            log(serde_json::json!({
                "kind":"window_paint", "hwnd":hwnd.0 as usize,
                "foreground":foreground.0 as usize, "active":active,
                "thread":GetCurrentThreadId(),
                "paint_rect":[ps.rcPaint.left,ps.rcPaint.top,ps.rcPaint.right,ps.rcPaint.bottom]
            }));
            APP.with(|cell| {
                if let Some(a) = cell.borrow().as_ref() {
                    let old_font = SelectObject(dc, a.font.0.into());
                    let px = |value| pixels(value, a.dpi);
                    let selected = a.tabs.iter().find(|tab| tab.index == a.active);
                    let selection = match selected {
                        Some(tab) if !a.mirror => format!(
                            "SELECTED: Tab {} - {}",
                            tab.index + 1,
                            ["RED", "GREEN", "BLUE"][tab.index % 3],
                        ),
                        Some(tab) => {
                            let mut name = [0u16; 256];
                            let length = GetWindowTextW(tab.hwnd, &mut name).max(0) as usize;
                            format!("SELECTED: {}", String::from_utf16_lossy(&name[..length]))
                        }
                        None => "No selected tab - choose a remaining taskbar preview.".to_owned(),
                    };
                    let mut title = wide(&selection);
                    let _ = TextOutW(dc, px(12), px(16), &title[..title.len() - 1]);
                    title = wide(&format!(
                        "{} | {} | {} tabs | generation {} | {} DPI",
                        if a.mirror { "HOST MIRROR" } else { "VM SOURCE" },
                        if active { "ACTIVE" } else { "INACTIVE" },
                        a.tabs.len(),
                        a.generation,
                        a.dpi
                    ));
                    let _ = TextOutW(dc, px(12), px(48), &title[..title.len() - 1]);
                    // Render only the selected tab's content. Showing all three
                    // swatches simultaneously made a successful Shell selection
                    // look unchanged apart from a small numeric status field.
                    if let Some(t) = selected {
                        let img = if a.mirror {
                            t.thumbnail.clone()
                        } else {
                            Some(fixture_image(t.index, a.generation, px(510), px(100)))
                        };
                        if let Some(img) = img
                            && let Ok(bmp) = img.bitmap()
                        {
                            let mem = CreateCompatibleDC(Some(dc));
                            let old = SelectObject(mem, bmp.0.into());
                            let _ = StretchBlt(
                                dc,
                                px(12),
                                px(85),
                                px(510),
                                px(100),
                                Some(mem),
                                0,
                                0,
                                img.width,
                                img.height,
                                SRCCOPY,
                            );
                            SelectObject(mem, old);
                            let _ = DeleteDC(mem);
                        }
                    }
                    title = wide("Choose another taskbar preview: this content changes color.");
                    let _ = TextOutW(dc, px(12), px(190), &title[..title.len() - 1]);
                    SelectObject(dc, old_font);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        if message == WM_DPICHANGED {
            let dpi = (word.0 & 0xffff) as u32;
            let bounds = *(long.0 as *const RECT);
            if let Err(error) = apply_dpi(hwnd, dpi, Some(bounds)) {
                log(serde_json::json!({"kind":"dpi_error","error":error.to_string()}));
            }
            return LRESULT(0);
        }
        if message == WM_ACTIVATE {
            log(
                serde_json::json!({"kind":"window_activation","hwnd":hwnd.0 as usize,
                    "active":word.0 & 0xffff != WA_INACTIVE as usize,
                    "activation_state":word.0 & 0xffff,"other_hwnd":long.0 as usize,
                    "foreground":GetForegroundWindow().0 as usize,"thread":GetCurrentThreadId()}),
            );
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
        if message == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        if message == RESTORE {
            activate_parent(hwnd);
            return LRESULT(0);
        }
        if message == MINIMIZE
            && APP.with(|cell| cell.borrow().as_ref().is_some_and(|app| !app.mirror))
        {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
            return LRESULT(0);
        }
        if message == WM_COMMAND {
            let id = word.0 & 0xffff;
            let msg = if id == 101 {
                REORDER
            } else if id == 102 {
                CHANGE
            } else {
                MINIMIZE
            };
            let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
            return LRESULT(0);
        }
        if [
            PUBLISH,
            REORDER,
            CHANGE,
            ACTIVATE,
            MINIMIZE,
            RESTORE,
            LOCAL_ACTION,
            UPDATE_SNAPSHOT,
        ]
        .contains(&message)
        {
            let result = APP.with(|cell| {
                let mut guard = cell.borrow_mut();
                match guard.as_mut() {
                    Some(app) => app.command(message, word),
                    None => Ok(CommandEffect::None),
                }
            });
            match result {
                Ok(CommandEffect::ActivateParent) => activate_parent(hwnd),
                Ok(CommandEffect::None) => {}
                Err(e) => log(serde_json::json!({"kind":"error","error":e.to_string()})),
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, message, word, long)
    }
}

pub fn run(initial: Option<Snapshot>) -> anyhow::Result<()> {
    unsafe {
        let mirror = initial.is_some();
        anyhow::ensure!(
            mirror || std::env::var("COMPUTERNAME").unwrap_or_default() == "ANYREMOTE-LAB",
            "source fixture runs only in dedicated VM"
        );
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let previous_dpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        anyhow::ensure!(!previous_dpi.0.is_null(), "SetThreadDpiAwarenessContext");
        let _dpi = DpiScope(previous_dpi);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        SetCurrentProcessExplicitAppUserModelID(if mirror {
            w!("AnyRemote.Lab.Tabs.Host")
        } else {
            w!("AnyRemote.Lab.Tabs.Source")
        })?;
        let instance = GetModuleHandleW(None)?;
        for (name, proc) in [
            (
                w!("AnyRemote.TabsMain"),
                parent as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
            ),
            (w!("AnyRemote.TabProxy"), proxy),
        ] {
            anyhow::ensure!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(proc),
                    hInstance: instance.into(),
                    lpszClassName: name,
                    hCursor: LoadCursorW(None, IDC_ARROW)?,
                    hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut _),
                    ..Default::default()
                }) != 0,
                "RegisterClass"
            );
        }
        let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
        taskbar.HrInit()?;
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            w!("AnyRemote.TabsMain"),
            if mirror {
                w!("AnyRemote - Tab Previews")
            } else {
                w!("AnyRemote VM Tab Source")
            },
            WS_OVERLAPPEDWINDOW,
            80,
            80,
            580,
            320,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let dpi = GetDpiForWindow(hwnd).max(96);
        let font = native_font(dpi)?;
        APP.with(|cell| {
            *cell.borrow_mut() = Some(App {
                taskbar,
                parent: hwnd,
                tabs: Vec::new(),
                mirror,
                generation: 0,
                ready: false,
                active: 0,
                pending: HashSet::new(),
                dpi,
                font,
            })
        });
        for (i, label) in ["Reorder", "Change images", "Minimize source"]
            .iter()
            .enumerate()
        {
            CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                text(&wide(label)),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                12 + i as i32 * 175,
                215,
                160,
                28,
                Some(hwnd),
                Some(HMENU((101 + i) as *mut _)),
                Some(instance.into()),
                None,
            )?;
        }
        apply_dpi(hwnd, dpi, None)?;
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            pixels(580, dpi),
            pixels(320, dpi),
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
        log(serde_json::json!({"kind":"window","hwnd":hwnd.0 as usize,"mirror":mirror}));
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        if let Some(snapshot) = initial {
            let incoming = Arc::new(Mutex::new(Some(snapshot)));
            let _ = INCOMING.set(incoming.clone());
            PostMessageW(Some(hwnd), UPDATE_SNAPSHOT, WPARAM(0), LPARAM(0))?;
            let window = hwnd.0 as usize;
            std::thread::spawn(move || {
                for line in std::io::stdin().lock().lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    if line.len() > 16 * 1024 * 1024 {
                        break;
                    }
                    if let Ok(s) = serde_json::from_str::<Snapshot>(&line) {
                        let wake = incoming.lock().unwrap().replace(s).is_none();
                        if wake {
                            let _ = PostMessageW(
                                Some(crate::hwnd(window as u64)),
                                UPDATE_SNAPSHOT,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
            });
            emit(serde_json::json!({"kind":"ready","hwnd":window,"pid":std::process::id()}));
        }
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        APP.with(|cell| cell.borrow_mut().take());
        CoUninitialize();
        Ok(())
    }
}
