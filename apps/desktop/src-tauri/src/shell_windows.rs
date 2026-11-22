use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND, LPARAM, LRESULT, WPARAM},
        Storage::EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_AppUserModel_PreventPinning},
        System::Com::StructuredStorage::PROPVARIANT,
        UI::{
            Shell::{
                DefSubclassProc,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                RemoveWindowSubclass, SetWindowSubclass,
            },
            WindowsAndMessaging::{
                CreateIcon, DestroyIcon, HICON, ICON_BIG, ICON_SMALL, SendMessageW, WM_NCDESTROY,
                WM_SETICON,
            },
        },
    },
    core::{Error, Result},
};

const SUBCLASS_ID: usize = 0x4152;

pub(super) struct Icon(HICON);

impl Icon {
    // The HWND borrows both icons until it is destroyed.
    pub(super) fn set_on(&self, hwnd: HWND) {
        for size in [ICON_SMALL, ICON_BIG] {
            // SAFETY: caller owns a live HWND on this thread and retains self.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(size as usize)),
                    Some(LPARAM(self.0.0 as isize)),
                );
            }
        }
    }

    pub(super) fn from_image(image: &tauri::image::Image<'_>) -> Result<Self> {
        Self::from_rgba(image.width(), image.height(), image.rgba())
    }

    pub(super) fn from_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Self> {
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
        for p in rgba.as_chunks::<4>().0 {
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
}
