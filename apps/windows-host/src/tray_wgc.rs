//! Event-driven Windows Graphics Capture (WGC) observer for `Shell_TrayWnd`.
//!
//! Replaces periodic full-taskbar `PrintWindow` polling on Windows 11+ (where
//! `GraphicsCaptureSession::SetIsBorderRequired(false)` is supported without a
//! yellow capture border). DWM delivers `FrameArrived` strictly when the
//! taskbar actually repaints; this worker GPU-crops only the tiny bounding box
//! enclosing the currently watched promoted tray icon tiles (~0.3 ms) and wakes
//! the tray observer only when pixels inside that crop actually change.

use anyhow::{Context, Result};
use anyremote_windows_capture::{Capture, ErrorKind, Options, Target};
use anyremote_windows_graphics::{Device, DevicePolicy};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HWND, RECT, WAIT_OBJECT_0},
        Graphics::Direct3D11::{
            D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
        },
        System::{
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
                RegOpenKeyExW, RegQueryValueExW,
            },
            Threading::{CreateEventW, INFINITE, SetEvent},
        },
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                DispatchMessageW, FindWindowW, GetWindowRect, IsWindowVisible, MSG,
                MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
                QS_ALLINPUT,
            },
        },
    },
    core::{PCWSTR, w},
};

/// Minimum Windows build supporting `GraphicsCaptureSession::SetIsBorderRequired(false)`
/// (Windows 11 / Windows Server 2022). Older Windows 10 builds would draw a
/// yellow border around `Shell_TrayWnd`, so we keep them on the borderless
/// fallback path.
const MIN_BORDERLESS_WGC_BUILD: u32 = 20_348;

/// Hardware/transport pacing ceiling on taskbar capture frames (pure resource
/// protection against high-FPS taskbar animations, unrelated to any app's
/// specific icon animation period).
const TASKBAR_WGC_MAX_FPS: u16 = 10;

/// Retry interval when `Shell_TrayWnd` is temporarily unavailable (e.g. during
/// an Explorer restart) while watched tray icons remain active.
const REATTACH_RETRY_MS: u32 = 1_000;

/// Safety pixel margin around the watched tray icon tile union so ring-backdrop
/// sampling never clips at the crop boundary.
const CROP_MARGIN_PX: i32 = 4;

#[derive(Clone)]
pub(crate) struct TaskbarFrameStrip {
    pub rect: RECT,
    pub dpi: u32,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

pub(crate) fn supports_borderless_wgc() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| windows_build_number().is_some_and(|b| b >= MIN_BORDERLESS_WGC_BUILD))
}

fn windows_build_number() -> Option<u32> {
    let mut hkey = HKEY::default();
    // SAFETY: read-only registry query of Windows CurrentVersion build number.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            Some(0),
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: closes owned registry key handle.
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }
    let _guard = KeyGuard(hkey);

    let mut kind = REG_VALUE_TYPE::default();
    let mut buf = [0u16; 64];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: reads `CurrentBuildNumber` REG_SZ into bounded stack buffer.
    let st = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(w!("CurrentBuildNumber").as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if st != ERROR_SUCCESS || kind != REG_SZ {
        return None;
    }
    let units = (bytes as usize / 2).min(buf.len());
    let end = buf[..units].iter().position(|&c| c == 0).unwrap_or(units);
    String::from_utf16_lossy(&buf[..end]).trim().parse().ok()
}

struct WatcherShared {
    watched_rects: Vec<RECT>,
    rects_revision: u64,
    acked_revision: u64,
    last_change_at: Option<Instant>,
    latest: Option<TaskbarFrameStrip>,
    dirty: bool,
    shutdown: bool,
}

impl WatcherShared {
    fn is_wedged(&self, now: Instant, timeout: Duration) -> bool {
        self.rects_revision != self.acked_revision
            && self
                .last_change_at
                .is_some_and(|changed| now.saturating_duration_since(changed) >= timeout)
    }
}

pub(crate) struct TaskbarWatcher {
    shared: Arc<Mutex<WatcherShared>>,
    ctrl_wake: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

impl TaskbarWatcher {
    pub(crate) fn start(observer_wake: Arc<OwnedHandle>) -> Result<Self> {
        let ctrl_wake = Arc::new(create_auto_event()?);
        let shared = Arc::new(Mutex::new(WatcherShared {
            watched_rects: Vec::new(),
            rects_revision: 0,
            acked_revision: 0,
            last_change_at: None,
            latest: None,
            dirty: false,
            shutdown: false,
        }));
        let t_shared = Arc::clone(&shared);
        let t_ctrl = Arc::clone(&ctrl_wake);
        let thread = thread::Builder::new()
            .name("anyremote-tray-wgc".into())
            .spawn(move || run_wgc_watcher(t_shared, t_ctrl, observer_wake))
            .context("spawn tray WGC watcher thread")?;
        Ok(Self {
            shared,
            ctrl_wake,
            thread: Some(thread),
        })
    }

    pub(crate) fn set_watched_rects(&self, rects: Vec<RECT>) {
        let changed = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if guard.watched_rects == rects {
                false
            } else {
                if rects.is_empty() {
                    guard.latest = None;
                    guard.dirty = false;
                }
                guard.watched_rects = rects;
                guard.rects_revision = guard.rects_revision.wrapping_add(1);
                if guard.last_change_at.is_none() {
                    guard.last_change_at = Some(Instant::now());
                }
                true
            }
        };
        if changed {
            signal_event(&self.ctrl_wake);
        }
    }

    /// Returns `true` when the WGC worker thread has failed to acknowledge a
    /// control update within `timeout` (for example, blocked inside a WinRT/DWM
    /// ALPC call during `GraphicsCaptureSession` setup or teardown).
    pub(crate) fn is_wedged(&self, now: Instant, timeout: Duration) -> bool {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.is_wedged(now, timeout)
    }

    pub(crate) fn has_dirty(&self) -> bool {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.dirty
    }

    pub(crate) fn take_dirty(&self) -> Option<TaskbarFrameStrip> {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.dirty {
            return None;
        }
        guard.dirty = false;
        guard.latest.clone()
    }

    pub(crate) fn peek_latest(&self) -> Option<TaskbarFrameStrip> {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.dirty = false;
        guard.latest.clone()
    }
}

impl Drop for TaskbarWatcher {
    fn drop(&mut self) {
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
        }
        signal_event(&self.ctrl_wake);
        // Never join the WGC worker synchronously: WinRT/DWM ALPC calls during
        // `Shell_TrayWnd` capture creation or `Close()` can wedge indefinitely,
        // which would deadlock `anyremote-tray-observer` and stall tray RPCs
        // for every subsequent client connection. Detaching lets healthy
        // workers exit cleanly on their own while isolating wedged ones.
        let _ = self.thread.take();
    }
}

fn create_auto_event() -> Result<OwnedHandle> {
    // SAFETY: creates an unnamed auto-reset Win32 event handle.
    let raw = unsafe { CreateEventW(None, false, false, None) }.context("CreateEventW")?;
    // SAFETY: transfers sole ownership of the newly created event handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
}

fn signal_event(ev: &OwnedHandle) {
    // SAFETY: signals live owned Win32 event handle.
    unsafe {
        let _ = SetEvent(HANDLE(ev.as_raw_handle()));
    }
}

/// Computes the physical screen rect and local `[x, y, w, h]` GPU crop box
/// covering all `watched_rects` inside `taskbar_rect` (clamped to the captured
/// WGC texture dimensions `frame_w x frame_h`).
pub(crate) fn compute_crop_box(
    taskbar_rect: RECT,
    frame_w: u32,
    frame_h: u32,
    watched_rects: &[RECT],
) -> Option<(RECT, [u32; 4])> {
    if frame_w == 0 || frame_h == 0 || watched_rects.is_empty() {
        return None;
    }
    let fw = frame_w as i32;
    let fh = frame_h as i32;
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;

    for r in watched_rects {
        let lx = (r.left - taskbar_rect.left - CROP_MARGIN_PX).clamp(0, fw);
        let ly = (r.top - taskbar_rect.top - CROP_MARGIN_PX).clamp(0, fh);
        let rx = (r.right - taskbar_rect.left + CROP_MARGIN_PX).clamp(0, fw);
        let ry = (r.bottom - taskbar_rect.top + CROP_MARGIN_PX).clamp(0, fh);
        if rx > lx && ry > ly {
            min_x = min_x.min(lx);
            min_y = min_y.min(ly);
            max_x = max_x.max(rx);
            max_y = max_y.max(ry);
        }
    }
    if min_x >= max_x || min_y >= max_y {
        return None;
    }
    let screen_rect = RECT {
        left: taskbar_rect.left + min_x,
        top: taskbar_rect.top + min_y,
        right: taskbar_rect.left + max_x,
        bottom: taskbar_rect.top + max_y,
    };
    Some((
        screen_rect,
        [
            min_x as u32,
            min_y as u32,
            (max_x - min_x) as u32,
            (max_y - min_y) as u32,
        ],
    ))
}

fn find_visible_shell_tray() -> Option<HWND> {
    // SAFETY: read-only lookup of the top-level Windows taskbar window.
    let hwnd = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }.ok()?;
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: read-only visibility query on the taskbar HWND.
    unsafe { IsWindowVisible(hwnd).as_bool() }.then_some(hwnd)
}

fn run_wgc_watcher(
    shared: Arc<Mutex<WatcherShared>>,
    ctrl_wake: Arc<OwnedHandle>,
    observer_wake: Arc<OwnedHandle>,
) {
    let _dpi = crate::native::PhysicalPixels::new().ok();
    let Ok(frame_event) = create_auto_event() else {
        return;
    };
    let frame_event = Arc::new(frame_event);
    let stopped = Arc::new(AtomicBool::new(false));

    let mut device: Option<Arc<Device>> = None;
    let mut capture: Option<(HWND, Capture)> = None;
    let mut staging: Option<(u32, u32, ID3D11Texture2D)> = None;
    let mut last_rects_revision = 0u64;
    let mut last_sent_key: Option<(RECT, u32, u32)> = None;
    let mut last_sent_bgra: Vec<u8> = Vec::new();
    let mut scratch_bgra: Vec<u8> = Vec::new();

    loop {
        let (watched_rects, rects_rev, shutdown) = {
            let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.watched_rects.clone(),
                guard.rects_revision,
                guard.shutdown,
            )
        };
        if shutdown {
            break;
        }
        if rects_rev != last_rects_revision {
            last_rects_revision = rects_rev;
            last_sent_key = None;
            last_sent_bgra.clear();
        }

        if watched_rects.is_empty() {
            capture = None;
            staging = None;
            last_sent_key = None;
            last_sent_bgra.clear();
        } else if capture.is_none()
            && let Some(hwnd) = find_visible_shell_tray()
        {
            if device.is_none() {
                device = Device::new(DevicePolicy::HardwareOrWarp).ok();
            }
            if let Some(dev) = device.as_ref() {
                let ev_cb = Arc::clone(&frame_event);
                let stop_cb = Arc::clone(&stopped);
                match Capture::start_with_device(
                    Arc::clone(dev),
                    Target::Window(hwnd),
                    Options {
                        cursor: false,
                        include_secondary_windows: false,
                        max_fps: TASKBAR_WGC_MAX_FPS,
                        allow_software: true,
                    },
                    move || {
                        if !stop_cb.load(Ordering::Acquire) {
                            signal_event(&ev_cb);
                        }
                    },
                ) {
                    Ok(cap) => {
                        capture = Some((hwnd, cap));
                    }
                    Err(err) => {
                        if err.kind() == ErrorKind::Platform {
                            device = None;
                        }
                        staging = None;
                    }
                }
            }
        }

        if let (Some((hwnd, cap)), Some(dev)) = (capture.as_mut(), device.as_ref()) {
            match cap.try_frame() {
                Ok(Some(frame)) => {
                    let [fw, fh] = frame.size();
                    let mut tb_rect = RECT::default();
                    // SAFETY: read-only taskbar rect & DPI queries.
                    let rect_ok = unsafe { GetWindowRect(*hwnd, &mut tb_rect) }.is_ok();
                    if rect_ok
                        && let Some((crop_screen_rect, [cx, cy, cw, ch])) =
                            compute_crop_box(tb_rect, fw, fh, &watched_rects)
                    {
                        let dpi = {
                            // SAFETY: read-only DPI query for live Shell_TrayWnd.
                            unsafe { GetDpiForWindow(*hwnd) }.max(96)
                        };
                        let recreate =
                            !matches!(staging, Some((sw, sh, _)) if sw == cw && sh == ch);
                        if recreate {
                            staging = create_staging_texture(frame.texture(), cw, ch)
                                .map(|tex| (cw, ch, tex));
                        }
                        if let Some((_, _, stg)) = staging.as_ref()
                            && copy_crop_to_bgra(
                                dev,
                                frame.texture(),
                                stg,
                                [cx, cy, cw, ch],
                                &mut scratch_bgra,
                            )
                        {
                            let key = (crop_screen_rect, cw, ch);
                            if last_sent_key != Some(key) || last_sent_bgra != scratch_bgra {
                                last_sent_key = Some(key);
                                last_sent_bgra.clear();
                                last_sent_bgra.extend_from_slice(&scratch_bgra);
                                let strip = TaskbarFrameStrip {
                                    rect: crop_screen_rect,
                                    dpi,
                                    width: cw,
                                    height: ch,
                                    bgra: scratch_bgra.clone(),
                                };
                                {
                                    let mut guard =
                                        shared.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.latest = Some(strip);
                                    guard.dirty = true;
                                }
                                signal_event(&observer_wake);
                            }
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    capture = None;
                    staging = None;
                    if err.kind() == ErrorKind::Platform {
                        device = None;
                    }
                }
            }
        }

        // Acknowledge `rects_rev` only after potentially blocking WGC capture
        // creation/teardown and frame reads have returned cleanly.
        let has_newer_revision = {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.acked_revision = rects_rev;
            if guard.rects_revision == rects_rev {
                guard.last_change_at = None;
                false
            } else {
                true
            }
        };
        if has_newer_revision {
            continue;
        }

        let timeout_ms = if capture.is_some() || watched_rects.is_empty() {
            INFINITE
        } else {
            REATTACH_RETRY_MS
        };
        let handles = [
            HANDLE(ctrl_wake.as_raw_handle()),
            HANDLE(frame_event.as_raw_handle()),
        ];
        // SAFETY: waits on live control/frame events while pumping Win32 messages
        // required by WGC for source-close notifications.
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&handles),
                timeout_ms,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        if wait.0 == WAIT_OBJECT_0.0 + handles.len() as u32 {
            // SAFETY: pumps pending messages on this dedicated watcher thread.
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    stopped.store(true, Ordering::Release);
    drop(capture);
    drop(staging);
    drop(device);
    // Keep handle valid until after capture drop finishes unsubscribing callbacks.
    let _ = &frame_event;
    let _ = CloseHandle;
}

fn create_staging_texture(
    src: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Option<ID3D11Texture2D> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: reads texture descriptor and owning D3D11 device from live capture frame.
    unsafe {
        src.GetDesc(&mut desc);
        let dev = src.GetDevice().ok()?;
        desc.Width = width;
        desc.Height = height;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut tex = None;
        dev.CreateTexture2D(&desc, None, Some(&mut tex)).ok()?;
        tex
    }
}

fn copy_crop_to_bgra(
    device: &Device,
    src: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    crop: [u32; 4],
    out: &mut Vec<u8>,
) -> bool {
    let [cx, cy, cw, ch] = crop;
    let row_bytes = (cw as usize).saturating_mul(4);
    let total_bytes = row_bytes.saturating_mul(ch as usize);
    if total_bytes == 0 {
        return false;
    }
    let src_box = D3D11_BOX {
        left: cx,
        top: cy,
        front: 0,
        right: cx + cw,
        bottom: cy + ch,
        back: 1,
    };
    device.with_context(|ctx| {
        // SAFETY: `staging` is `cw x ch` BGRA staging texture matching `src_box` on the same device.
        unsafe {
            ctx.CopySubresourceRegion(staging, 0, 0, 0, 0, src, 0, Some(&src_box));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .is_err()
            {
                return false;
            }
            out.resize(total_bytes, 0);
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData.cast::<u8>();
            for y in 0..ch as usize {
                let src_row = std::slice::from_raw_parts(base.add(y * pitch), row_bytes);
                out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
            }
            ctx.Unmap(staging, 0);
            true
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_crop_box_unions_watched_tiles_with_margin_and_clamps_to_frame() {
        let tb = RECT {
            left: 0,
            top: 2064,
            right: 3840,
            bottom: 2160,
        };
        let icon_a = RECT {
            left: 3100,
            top: 2064,
            right: 3164,
            bottom: 2160,
        };
        let icon_b = RECT {
            left: 3228,
            top: 2064,
            right: 3292,
            bottom: 2160,
        };
        let (screen, [cx, cy, cw, ch]) =
            compute_crop_box(tb, 3840, 96, &[icon_a, icon_b]).expect("crop box");
        assert_eq!([cx, cy, cw, ch], [3096, 0, 200, 96]);
        assert_eq!(
            screen,
            RECT {
                left: 3096,
                top: 2064,
                right: 3296,
                bottom: 2160,
            }
        );

        // Rect completely outside the taskbar returns None.
        let outside = RECT {
            left: 100,
            top: 100,
            right: 164,
            bottom: 196,
        };
        assert!(compute_crop_box(tb, 3840, 96, &[outside]).is_none());
        assert!(compute_crop_box(tb, 3840, 96, &[]).is_none());
    }

    #[test]
    fn wedged_detection_tracks_unacked_revision_without_resetting_oldest_change() {
        let t0 = Instant::now();
        let timeout = Duration::from_secs(3);
        let mut state = WatcherShared {
            watched_rects: Vec::new(),
            rects_revision: 0,
            acked_revision: 0,
            last_change_at: None,
            latest: None,
            dirty: false,
            shutdown: false,
        };
        assert!(!state.is_wedged(t0 + Duration::from_secs(10), timeout));

        // Revision bumped at t0; not wedged before timeout, wedged at/after timeout.
        state.rects_revision = 1;
        state.last_change_at = Some(t0);
        assert!(!state.is_wedged(t0 + Duration::from_secs(2), timeout));
        assert!(state.is_wedged(t0 + Duration::from_secs(3), timeout));

        // Once the worker acknowledges the latest revision, wedge state clears.
        state.acked_revision = 1;
        state.last_change_at = None;
        assert!(!state.is_wedged(t0 + Duration::from_secs(10), timeout));
    }

    #[test]
    fn dropping_wedged_watcher_does_not_block_caller() {
        let ctrl_wake = Arc::new(create_auto_event().expect("ctrl event"));
        let unblock = Arc::new(create_auto_event().expect("unblock event"));
        let shared = Arc::new(Mutex::new(WatcherShared {
            watched_rects: Vec::new(),
            rects_revision: 1,
            acked_revision: 0,
            last_change_at: Some(Instant::now() - Duration::from_secs(5)),
            latest: None,
            dirty: false,
            shutdown: false,
        }));
        let unblock_worker = Arc::clone(&unblock);
        let handle = thread::spawn(move || {
            // Simulate a WGC worker thread blocked in WinRT ALPC until released.
            let h = [HANDLE(unblock_worker.as_raw_handle())];
            // SAFETY: waits on live owned Win32 event handle in test thread.
            unsafe {
                let _ = windows::Win32::System::Threading::WaitForMultipleObjects(&h, false, 5_000);
            }
        });
        let watcher = TaskbarWatcher {
            shared,
            ctrl_wake,
            thread: Some(handle),
        };
        assert!(watcher.is_wedged(Instant::now(), Duration::from_secs(3)));

        let started = Instant::now();
        drop(watcher);
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "TaskbarWatcher::drop must never block on a wedged worker thread"
        );
        signal_event(&unblock);
    }
}
