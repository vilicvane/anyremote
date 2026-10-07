//! Independent auxiliary window capture. Discovery follows native events, and
//! every input validates a window lifetime plus a fresh image geometry.
use super::{CapturePump, CapturedUpdate, Target};
use crate::{
    host_events::{STYLE, Signal, WindowRevisions},
    remote_wire::{MAX_DIMENSION, MAX_SURFACES, SurfaceInfo, SurfaceKey},
    source_geometry::{CaptureGeometry, NativeGeometry},
    text_style::TextStyleReader,
};
use anyhow::{Result, ensure};
use std::{
    collections::HashMap,
    mem::size_of,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        UI::{Input::KeyboardAndMouse::IsWindowEnabled, WindowsAndMessaging::*},
    },
    core::BOOL,
};

pub fn image_bounds(hwnd: HWND) -> Result<[i32; 4]> {
    let mut r = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut r as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
        .is_err()
            || r.right <= r.left
            || r.bottom <= r.top
        {
            GetWindowRect(hwnd, &mut r)?;
        }
    }
    ensure!(
        r.right > r.left && r.bottom > r.top,
        "empty auxiliary image"
    );
    Ok([r.left, r.top, r.right, r.bottom])
}
pub fn capture_geometry(hwnd: HWND, pid: u32, full: bool) -> Result<NativeGeometry> {
    let mut g = NativeGeometry::read(hwnd, pid)?;
    if full {
        g.client = image_bounds(hwnd)?;
    }
    Ok(g)
}

pub struct Entry {
    pub info: SurfaceInfo,
    pub geometry: CaptureGeometry,
    pub capture: CapturePump,
    pub style: TextStyleReader,
    pub no_activate: bool,
    pub focus_owner: Option<HWND>,
    pub ready: bool,
    lifetime: u64,
    revision: Arc<AtomicU64>,
}

pub struct Surfaces {
    pub max_fps: u16,
    pub entries: HashMap<u64, Entry>,
    pub order: Vec<u64>,
    pub revision: u64,
    pub book: Arc<Mutex<WindowRevisions>>,
    next_id: u64,
    retired: Vec<std::thread::JoinHandle<()>>,
}
impl Surfaces {
    pub fn new(book: Arc<Mutex<WindowRevisions>>) -> Self {
        Self {
            max_fps: anyremote_probe::frame_pacing::DEFAULT_MAX_FPS,
            entries: HashMap::new(),
            order: vec![],
            revision: 1,
            book,
            next_id: 0,
            retired: vec![],
        }
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        for worker in self.retired.drain(..) {
            let _ = worker.join();
        }
        self.order.clear();
        self.revision += 1;
    }
    pub fn roster(&self) -> Vec<SurfaceInfo> {
        self.order
            .iter()
            .filter_map(|id| {
                self.entries.get(id).map(|e| {
                    let mut info = e.info.clone();
                    info.ready = e.ready;
                    info
                })
            })
            .collect()
    }

    pub fn refresh(&mut self, root: &Target, wake: Arc<Signal>, origin: Instant) -> Result<bool> {
        // Native events drive cleanup. Closing a popup must not wait on its
        // GPU Map on the input thread; connection teardown joins after key release.
        self.retired.retain(|worker| !worker.is_finished());
        let before = self.roster();
        let root_origin = root
            .client_geometry()
            .map(|(p, _, _)| p)
            .unwrap_or_default();
        let root_hidden =
            unsafe { !IsWindowVisible(root.hwnd).as_bool() || IsIconic(root.hwnd).as_bool() };
        let windows = if root_hidden {
            vec![]
        } else {
            enumerate(root)?
        };
        let mut order = vec![];
        for (hwnd, pid, owner, no_activate) in windows.into_iter().take(MAX_SURFACES) {
            let Ok(native) = capture_geometry(hwnd, pid, true) else {
                continue;
            };
            if native.width() > MAX_DIMENSION || native.height() > MAX_DIMENSION {
                continue;
            }
            let (lifetime, revision) = self.book.lock().unwrap().get(hwnd.0 as usize);
            let existing = self
                .entries
                .iter()
                .find(|(_, e)| {
                    e.info.hwnd == hwnd.0 as u64 && e.info.pid == pid && e.lifetime == lifetime
                })
                .map(|(id, _)| *id);
            let id = match existing {
                Some(id) => id,
                None => {
                    ensure!(
                        self.retired.len() + self.entries.len() < MAX_SURFACES * 2,
                        "auxiliary capture workers are stalled; disconnect to clean up"
                    );
                    self.next_id += 1;
                    let id = self.next_id;
                    let revision = Arc::new(AtomicU64::new(revision));
                    let capture = CapturePump::start(
                        hwnd,
                        pid,
                        wake.clone(),
                        origin,
                        revision.clone(),
                        true,
                        self.max_fps,
                    )?;
                    let geometry = CaptureGeometry::new(
                        native.clone(),
                        revision.load(Ordering::Acquire),
                        1,
                        None,
                    );
                    capture.set_geometry(geometry.clone());
                    let style_wake = wake.clone();
                    let style = TextStyleReader::new_with_notification(
                        hwnd,
                        pid,
                        Some(Arc::new(move || style_wake.notify(STYLE))),
                    )?;
                    self.entries.insert(
                        id,
                        Entry {
                            info: SurfaceInfo {
                                key: SurfaceKey { id, generation: 1 },
                                pid,
                                hwnd: hwnd.0 as u64,
                                owner: owner.0 as u64,
                                rect: [0; 4],
                                dpi: native.dpi,
                                title: String::new(),
                                enabled: true,
                                no_activate,
                                focused: false,
                                ready: false,
                                maximized: false,
                            },
                            geometry,
                            capture,
                            style,
                            no_activate,
                            focus_owner: None,
                            ready: false,
                            lifetime,
                            revision,
                        },
                    );
                    id
                }
            };
            let entry = self.entries.get_mut(&id).unwrap();
            if entry.geometry.native_revision == revision
                && entry.geometry.native.same_surface(&native)
            {
                // Placement metadata moves independently of the capture epoch.
                entry.geometry.native = native.clone();
            } else if entry.geometry.changed(&native, revision) {
                entry.info.key.generation += 1;
                entry.revision.store(revision, Ordering::Release);
                entry.geometry =
                    CaptureGeometry::new(native.clone(), revision, entry.info.key.generation, None);
                entry.ready = false;
                entry.capture.set_geometry(entry.geometry.clone());
            }
            let r = native.client;
            let mut title = [0u16; 512];
            let length = unsafe { GetWindowTextW(hwnd, &mut title) }.max(0) as usize;
            let fg = unsafe { GetForegroundWindow() };
            // A native popup menu normally keeps foreground/focus on its owner.
            // This exception is limited to a no-activate window in that UI thread.
            entry.focus_owner = if no_activate
                && unsafe {
                    GetWindowThreadProcessId(hwnd, None) == GetWindowThreadProcessId(fg, None)
                } {
                Some(fg)
            } else {
                None
            };
            entry.info.rect = [
                r[0] - root_origin.x,
                r[1] - root_origin.y,
                r[2] - root_origin.x,
                r[3] - root_origin.y,
            ];
            entry.info.dpi = native.dpi;
            entry.info.title = String::from_utf16_lossy(&title[..length]);
            entry.info.enabled = unsafe { IsWindowEnabled(hwnd).as_bool() };
            entry.info.focused = fg == hwnd;
            entry.info.maximized = unsafe { IsZoomed(hwnd).as_bool() };
            entry.info.no_activate = no_activate;
            entry.no_activate = no_activate;
            order.push(id);
        }
        self.entries.retain(|id, entry| {
            if order.contains(id) {
                return true;
            }
            if let Some(worker) = entry.capture.retire() {
                self.retired.push(worker);
            }
            false
        });
        self.order = order;
        let changed = before != self.roster();
        if changed {
            self.revision += 1;
        }
        Ok(changed)
    }
    pub fn take_frames(&mut self) -> Vec<(SurfaceKey, CapturedUpdate)> {
        let mut frames = vec![];
        for entry in self.entries.values_mut() {
            if let Some(frame) = entry.capture.take() {
                if frame.geometry.info.generation != entry.info.key.generation {
                    continue;
                }
                let ready = frame.frame.is_ok();
                if entry.ready != ready {
                    self.revision += 1;
                }
                entry.ready = ready;
                frames.push((entry.info.key, frame));
            }
        }
        frames
    }
    pub fn target(&self, key: SurfaceKey) -> Result<Target> {
        let e = self
            .entries
            .get(&key.id)
            .ok_or_else(|| anyhow::anyhow!("auxiliary window closed"))?;
        ensure!(
            e.info.key == key && e.ready,
            "auxiliary window geometry is stale or awaits its first frame"
        );
        let hwnd = HWND(e.info.hwnd as *mut _);
        let current = self.book.lock().unwrap().get(hwnd.0 as usize);
        ensure!(
            current == (e.lifetime, e.geometry.native_revision),
            "auxiliary lifetime or native layout changed"
        );
        ensure!(
            capture_geometry(hwnd, e.info.pid, true)? == e.geometry.native,
            "auxiliary window moved before input"
        );
        let mut target = Target::new(hwnd.0 as usize, e.info.pid)?;
        target.full_window = true;
        target.focus_owner = e.focus_owner;
        Ok(target)
    }
}

pub fn validate_foreground_family(root: &Target, foreground: HWND) -> Result<()> {
    unsafe {
        // GetForegroundWindow may be null while Windows switches activation.
        // Holding ownership in this interval permits only cleanup; DOWN still
        // requires a live, enabled target with verified focus.
        if foreground.0.is_null() || !IsWindow(Some(foreground)).as_bool() {
            return Ok(());
        }
        let mut pid = 0;
        GetWindowThreadProcessId(foreground, Some(&mut pid));
        ensure!(
            pid == root.pid || anyremote_probe::window_family::owned_by(foreground, root.hwnd),
            "foreground left the selected APP family: hwnd={} pid={pid}",
            foreground.0 as usize
        );
    }
    Ok(())
}

fn enumerate(root: &Target) -> Result<Vec<(HWND, u32, HWND, bool)>> {
    struct Found {
        root: HWND,
        pid: u32,
        windows: Vec<(HWND, u32, HWND, bool)>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let f = &mut *(lp.0 as *mut Found);
            if hwnd == f.root || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
            // Same-process APP windows plus an explicit owner chain to the selected
            // root. Do not enroll unrelated windows merely because they overlap.
            if pid != f.pid && !anyremote_probe::window_family::owned_by(hwnd, f.root) {
                return BOOL(1);
            }
            let mut cls = [0u16; 128];
            let n = GetClassNameW(hwnd, &mut cls).max(0) as usize;
            let cls = String::from_utf16_lossy(&cls[..n]);
            if matches!(cls.as_str(), "IME" | "MSCTFIME UI" | "CiceroUIWndFrame") {
                return BOOL(1);
            }
            let no_activate = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0 != 0
                || cls == "#32768"
                || cls == "tooltips_class32";
            f.windows.push((hwnd, pid, owner, no_activate));
            BOOL(1)
        }
    }
    let mut found = Found {
        root: root.hwnd,
        pid: root.pid,
        windows: vec![],
    };
    unsafe {
        EnumWindows(Some(visit), LPARAM((&mut found as *mut Found) as isize))?;
    }
    Ok(found.windows)
}
