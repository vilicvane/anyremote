use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, WPARAM},
        Storage::EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_AppUserModel_PreventPinning},
        System::Com::StructuredStorage::PROPVARIANT,
        UI::{
            HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
            Shell::{
                DefSubclassProc,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                RemoveWindowSubclass, SetWindowSubclass,
            },
            WindowsAndMessaging::{
                CopyIcon, CreateIcon, DestroyIcon, HICON, ICON_BIG, ICON_SMALL, SM_CXSMICON,
                SendMessageW, WM_NCDESTROY, WM_SETICON,
            },
        },
    },
    core::{Error, Result},
};

const SUBCLASS_ID: usize = 0x4152;

struct OwnedBrandWindowIcon {
    edges: (u32, u32),
    big: isize,
    small: isize,
}

impl Drop for OwnedBrandWindowIcon {
    fn drop(&mut self) {
        for raw in [self.big, self.small] {
            if raw != 0 {
                // SAFETY: destroys owned HICON created by `create_hicon` after replacement/shutdown.
                unsafe {
                    let _ = DestroyIcon(HICON(raw as *mut _));
                }
            }
        }
    }
}

static LAUNCHER_BRAND_ICON: std::sync::Mutex<Option<OwnedBrandWindowIcon>> =
    std::sync::Mutex::new(None);

/// Applies crisp, DPI-matched `ICON_BIG` (exact 24dp taskbar pixel grid, e.g.
/// 48px at 200% DPI) and `ICON_SMALL` (`SM_CXSMICON`) brand icons to the main
/// launcher/settings HWND so Windows never upscales a 32px default icon.
pub(super) fn apply_brand_window_icon(hwnd: HWND) {
    let edges @ (big_edge, small_edge) = window_icon_edges(hwnd);
    if let Ok(guard) = LAUNCHER_BRAND_ICON.lock()
        && guard
            .as_ref()
            .is_some_and(|existing| existing.edges == edges)
    {
        return;
    }
    let brand = crate::icons::brand();
    let Some(big_img) = crate::icons::resize_lanczos3(&brand, big_edge, big_edge) else {
        return;
    };
    let Some(small_img) = crate::icons::resize_lanczos3(&brand, small_edge, small_edge) else {
        return;
    };
    let Ok(icon) = Icon::from_pair(&big_img, &small_img) else {
        return;
    };
    icon.set_on(hwnd);
    let big_raw = icon.big.0 as isize;
    let small_raw = icon.small.map_or(0, |h| h.0 as isize);
    // Transfer HICON ownership into `OwnedBrandWindowIcon` without running `Icon::drop`.
    std::mem::forget(icon);
    if let Ok(mut guard) = LAUNCHER_BRAND_ICON.lock() {
        *guard = Some(OwnedBrandWindowIcon {
            edges,
            big: big_raw,
            small: small_raw,
        });
    }
}

pub(super) fn clear_brand_window_icon() {
    if let Ok(mut guard) = LAUNCHER_BRAND_ICON.lock() {
        guard.take();
    }
}

pub(super) struct Icon {
    big: HICON,
    small: Option<HICON>,
}

/// Query exact native Windows 11 taskbar (`ICON_BIG`) and small titlebar
/// (`ICON_SMALL`) icon pixel edges for `hwnd`'s current monitor DPI.
///
/// Windows 11 renders taskbar buttons at `24dp` (`24 * dpi / 96`, e.g. `48px`
/// at 200% DPI), whereas `SM_CXICON` returns `32dp` (`64px` at 200%), forcing
/// Explorer to bilinear-downscale `64 -> 48` (`0.75x`) and soften thin icon
/// strokes and corner badges. Matching the exact `24dp` taskbar pixel grid
/// gives 1:1 pixel-sharp icons with zero fractional shell resampling.
pub(super) fn window_icon_edges(hwnd: HWND) -> (u32, u32) {
    // SAFETY: read-only DPI and system metrics queries on a live HWND.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let big_edge = ((dpi * 24 + 48) / 96).clamp(24, 96);
    // SAFETY: read-only system metrics query for the resolved DPI.
    let small = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
    let small_edge = if small > 0 {
        small as u32
    } else {
        ((dpi * 16 + 48) / 96).max(16)
    }
    .clamp(16, 64);
    (big_edge, small_edge)
}

impl Icon {
    // The HWND borrows both icons until it is destroyed.
    pub(super) fn set_on(&self, hwnd: HWND) {
        let small = self.small.unwrap_or(self.big);
        for (size, handle) in [(ICON_SMALL, small), (ICON_BIG, self.big)] {
            // SAFETY: caller owns a live HWND on this thread and retains self.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(size as usize)),
                    Some(LPARAM(handle.0 as isize)),
                );
            }
        }
    }

    /// Rotates the retained `HICON` handles via `CopyIcon` so `DefWindowProcW`
    /// observes a real `old_hicon -> new_hicon` transition and posts
    /// `HSHELL_REDRAW` to Explorer after `ITaskbarList::AddTab`, without ever
    /// writing a `NULL` handle into the window's icon slots (which would race
    /// cross-process `WM_GETICON` queries from `Taskbar.View.dll`).
    pub(super) fn rotate_on(&mut self, hwnd: HWND) {
        // SAFETY: `self.big` and `self.small` are live owned HICONs.
        let duplicated = unsafe {
            CopyIcon(self.big).and_then(|big| {
                let small = match self.small {
                    Some(handle) => match CopyIcon(handle) {
                        Ok(copy) => Some(copy),
                        Err(error) => {
                            let _ = DestroyIcon(big);
                            return Err(error);
                        }
                    },
                    None => None,
                };
                Ok(Self { big, small })
            })
        };
        match duplicated {
            Ok(fresh) => {
                fresh.set_on(hwnd);
                // Previous handles are destroyed only after both WM_SETICON
                // calls have replaced the window's icon slots.
                *self = fresh;
            }
            Err(_) => {
                self.set_on(hwnd);
            }
        }
    }

    pub(super) fn from_image(image: &tauri::image::Image<'_>) -> Result<Self> {
        Self::from_rgba(image.width(), image.height(), image.rgba())
    }

    /// Build separate DPI-matched `ICON_BIG` and `ICON_SMALL` native HICONs so
    /// Windows does not coarsely rescale a single bitmap between title bars,
    /// preview headers, taskbar buttons, and Alt-Tab.
    pub(super) fn from_pair(
        big: &tauri::image::Image<'_>,
        small: &tauri::image::Image<'_>,
    ) -> Result<Self> {
        let big_handle = create_hicon(big.width(), big.height(), big.rgba())?;
        let small_handle = match create_hicon(small.width(), small.height(), small.rgba()) {
            Ok(handle) => handle,
            Err(error) => {
                // SAFETY: big_handle was created above and is not shared.
                unsafe {
                    let _ = DestroyIcon(big_handle);
                }
                return Err(error);
            }
        };
        Ok(Self {
            big: big_handle,
            small: Some(small_handle),
        })
    }

    pub(super) fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Self> {
        create_hicon(width, height, rgba).map(|big| Self { big, small: None })
    }
}

fn create_hicon(width: u32, height: u32, rgba: &[u8]) -> Result<HICON> {
    if !(1..=1024).contains(&width)
        || !(1..=1024).contains(&height)
        || rgba.len() != (width * height * 4) as usize
    {
        return Err(Error::new(
            windows::Win32::Foundation::E_INVALIDARG,
            "Invalid icon extent",
        ));
    }
    let width = width as usize;
    let height = height as usize;
    let mut bgra = Vec::with_capacity(rgba.len());
    let mask_stride = width.div_ceil(16) * 2;
    let mut mask = vec![0u8; mask_stride * height];
    for (y, row) in rgba.chunks_exact(width * 4).enumerate() {
        for (x, &[r, g, b, a]) in row.as_chunks::<4>().0.iter().enumerate() {
            if a == 0 {
                // User32 falls back to AND/XOR when every alpha byte is zero.
                mask[y * mask_stride + x / 8] |= 0x80 >> (x % 8);
                bgra.extend_from_slice(&[0; 4]);
            } else {
                // CreateIcon takes straight color. User32 applies the alpha
                // when it draws the HICON onto a title bar or taskbar.
                bgra.extend_from_slice(&[b, g, r, a]);
            }
        }
    }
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
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: these icons are exclusively owned and outlive their HWND.
        unsafe {
            let _ = DestroyIcon(self.big);
            if let Some(small) = self.small {
                let _ = DestroyIcon(small);
            }
        }
    }
}

pub(super) fn remote_anchor_id(backend: &str) -> String {
    let mut hash = Sha256::new();
    hash.update((backend.len() as u64).to_be_bytes());
    hash.update(backend.as_bytes());
    format!("AnyRemote.Remote.{:x}", hash.finalize())
}

pub(super) fn application_id(backend: &str, application: &str) -> String {
    // Length prefixes avoid ambiguous concatenation; hashing bounds arbitrary
    // future backend identities to Windows' 128-character AppUserModelID limit.
    let mut hash = Sha256::new();
    for part in [backend, application] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("AnyRemote.App.{:x}", hash.finalize())
}

/// The caller must own a live window and execute on its UI thread.
pub(super) fn install(hwnd: HWND, identity: &str, mapped: bool) -> Result<()> {
    // SAFETY: the host calls this on the owning UI thread for its live HWND.
    // The callback has static lifetime and stores no pointer or borrowed data.
    unsafe {
        if !SetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, 0).as_bool() {
            return Err(Error::new(
                E_FAIL,
                "Cannot install taskbar property cleanup",
            ));
        }
        let result = (|| {
            let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd)?;
            // Mappings do not yet have a persistent relaunch target. Suppress a
            // misleading pin/relaunch entry until that route is implemented.
            store.SetValue(
                &PKEY_AppUserModel_PreventPinning,
                &PROPVARIANT::from(mapped),
            )?;
            store.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(identity))
        })();
        if result.is_err() {
            let _ = clear(hwnd);
            let _ = RemoveWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID);
        }
        result
    }
}

fn clear(hwnd: HWND) -> Result<()> {
    // SAFETY: called only while the owned window is still alive, on its UI thread.
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd)?;
        let empty = PROPVARIANT::default();
        let identity = store.SetValue(&PKEY_AppUserModel_ID, &empty);
        let pinning = store.SetValue(&PKEY_AppUserModel_PreventPinning, &empty);
        identity.and(pinning)
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        super::jumplist::unregister_hwnd(hwnd.0 as isize);
        // Clear properties before destruction, including title-bar close, host
        // destroy and shutdown. Windows does not release these values itself.
        if let Err(error) = clear(hwnd) {
            diagnostic!("Failed to clear taskbar identity: {error}");
        }
        // SAFETY: removing this exact live subclass from its owning callback.
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID);
        }
    }
    // SAFETY: forward the original unmodified message to the remaining chain.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::{
            System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
            },
        },
        core::w,
    };

    #[test]
    fn native_icons_composite_the_source_alpha_once_and_preserve_transparency() {
        use windows::Win32::{
            Foundation::COLORREF,
            Graphics::Gdi::{
                CreateBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetPixel, SelectObject,
                SetPixelV,
            },
            UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx},
        };

        // An odd width exercises the alignment of the monochrome AND mask.
        const WIDTH: i32 = 17;
        const HEIGHT: i32 = 3;
        let transparent = [255, 127, 80, 0].repeat((WIDTH * HEIGHT) as usize);
        let mut rgba = transparent.clone();
        rgba[..4].copy_from_slice(&[255, 0, 0, 128]);
        let last = rgba.len() - 4;
        rgba[last..].copy_from_slice(&[0, 0, 255, 255]);
        let render = |pixels: &[u8], background: COLORREF| {
            let icon = Icon::from_rgba(WIDTH as u32, HEIGHT as u32, pixels).unwrap();
            // SAFETY: this memory DC and bitmap are private to the test. Remove
            // the bitmap from the DC before deleting either native resource.
            unsafe {
                let dc = CreateCompatibleDC(None);
                let bitmap = CreateBitmap(WIDTH, HEIGHT, 1, 32, None);
                assert!(!dc.is_invalid() && !bitmap.is_invalid());
                let old = SelectObject(dc, bitmap.into());
                let points = [(0, 0), (8, 1), (16, 2)];
                for (x, y) in points {
                    assert!(SetPixelV(dc, x, y, background).as_bool());
                }
                DrawIconEx(dc, 0, 0, icon.big, WIDTH, HEIGHT, 0, None, DI_NORMAL).unwrap();
                let result = points.map(|(x, y)| GetPixel(dc, x, y).0);
                SelectObject(dc, old);
                assert!(DeleteObject(bitmap.into()).as_bool());
                assert!(DeleteDC(dc).as_bool());
                result
            }
        };
        // COLORREF is 0x00bbggrr.
        assert_eq!(render(&rgba, COLORREF(0)), [0x80, 0, 0xff0000]);
        assert_eq!(
            render(&rgba, COLORREF(0xffffff)),
            [0x7f7fff, 0xffffff, 0xff0000]
        );
        assert_eq!(render(&transparent, COLORREF(0x315579)), [0x315579; 3]);
    }

    #[test]
    fn identity_separates_apps_and_backends_without_ambiguous_boundaries() {
        let identity = application_id("studio", "code");
        assert_eq!(identity, application_id("studio", "code"));
        assert_ne!(identity, application_id("studio", "music"));
        assert_ne!(identity, application_id("dev", "code"));
        assert_ne!(application_id("a-b", "c"), application_id("a", "b-c"));
        assert!(application_id(&"远端".repeat(100), &"app".repeat(100)).len() <= 128);
        assert!(!identity.contains(char::is_whitespace));
    }

    #[test]
    fn native_window_properties_group_by_application_and_are_cleared() {
        // SAFETY: this test owns the COM apartment and all three hidden windows,
        // uses them on this thread, and destroys them before uninitializing COM.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let mut windows = Vec::new();
            for application in ["code", "code", "music"] {
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    w!("AnyRemote shell test"),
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
                .unwrap();
                install(hwnd, &application_id("studio", application), true).unwrap();
                let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).unwrap();
                windows.push((hwnd, store));
            }
            let values: Vec<_> = windows
                .iter()
                .map(|(_, store)| store.GetValue(&PKEY_AppUserModel_ID).unwrap().to_string())
                .collect();
            assert_eq!(values[0], values[1]);
            assert_ne!(values[0], values[2]);
            for (hwnd, store) in windows {
                assert!(
                    bool::try_from(&store.GetValue(&PKEY_AppUserModel_PreventPinning).unwrap())
                        .unwrap()
                );
                // Keep the store alive across destruction to verify the callback
                // released both properties, rather than relying on explicit clear.
                DestroyWindow(hwnd).unwrap();
                assert!(store.GetValue(&PKEY_AppUserModel_ID).unwrap().is_empty());
                assert!(
                    store
                        .GetValue(&PKEY_AppUserModel_PreventPinning)
                        .unwrap()
                        .is_empty()
                );
            }
            CoUninitialize();
        }
    }

    #[test]
    fn icon_rotate_on_swaps_to_distinct_non_null_handles() {
        use windows::Win32::UI::WindowsAndMessaging::WM_GETICON;

        let big_rgba = [10u8, 20, 30, 255].repeat(4);
        let small_rgba = [40u8, 50, 60, 255].repeat(4);
        let big = tauri::image::Image::new(&big_rgba, 2, 2);
        let small = tauri::image::Image::new(&small_rgba, 2, 2);
        let mut icon = Icon::from_pair(&big, &small).unwrap();
        // SAFETY: hidden window created and destroyed exclusively on this test thread.
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("AnyRemote icon rotation test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            icon.set_on(hwnd);
            let old_big = SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), None).0;
            let old_small =
                SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_SMALL as usize)), None).0;
            assert_ne!(old_big, 0);
            assert_ne!(old_small, 0);

            icon.rotate_on(hwnd);
            let new_big = SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), None).0;
            let new_small =
                SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_SMALL as usize)), None).0;
            assert_ne!(new_big, 0);
            assert_ne!(new_small, 0);
            assert_ne!(new_big, old_big);
            assert_ne!(new_small, old_small);
            DestroyWindow(hwnd).unwrap();
        }
    }
}
