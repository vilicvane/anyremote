//! Display scaling for the dedicated VM's active remote IDD session.
//!
//! The experiment updates display path zero, which carries Explorer's primary
//! taskbar. This changes the source's monitor DPI rather than scaling captured
//! pixels. Session creation and driver installation belong to the lab controller.

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::{
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
            CM_Get_Device_Interface_ListW, CR_BUFFER_SMALL, CR_SUCCESS,
        },
        Foundation::{CloseHandle, GENERIC_WRITE, HANDLE, HWND, LPARAM, LRESULT, WPARAM},
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            IO::DeviceIoControl, LibraryLoader::GetModuleHandleW, RemoteDesktop::*,
            Threading::GetCurrentProcessId,
        },
        UI::WindowsAndMessaging::*,
    },
    core::{GUID, PCWSTR, w},
};

const CONTROL_INTERFACE: GUID = GUID::from_u128(0x6728b82e_105e_4fa7_b694_249dd48bf120);
// Version 1: [version, display index, scale percent]. The driver preserves all
// other display paths under its configuration lock.
const SET_MONITOR_SCALE_IOCTL: u32 = (0x22 << 16) | (2 << 14) | (0x811 << 2);

struct Device(HANDLE);

impl Drop for Device {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn scale_percent(dpi: u32) -> Result<u32> {
    ensure!((96..=480).contains(&dpi), "remote IDD supports 96..480 DPI");
    Ok((dpi * 100 + 48) / 96)
}

/// Request DPI for the first display of this process's remote IDD session.
///
/// Returns the requested scale percentage. Success means that Windows accepted
/// the configuration; it does not mean that Explorer or the APP has applied it.
/// The caller must observe actual window DPI and a new capture generation before
/// accepting input against the new geometry. The OS may override the DPI hint.
///
/// This synchronous control operation is restricted to `ANYREMOTE-LAB` and a
/// nonzero user session. It never installs a driver, creates a session, changes
/// the console display settings, or falls back to another session's device.
pub fn request_dpi(dpi: u32) -> Result<u32> {
    let scale = scale_percent(dpi)?;
    let session = Session::current()?;
    let path = &session.path;
    let device = Device(
        unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        }
        .context("open this session's remote IDD")?,
    );
    let request = [1_u32, 0, scale];
    let mut returned = 0;
    unsafe {
        DeviceIoControl(
            device.0,
            SET_MONITOR_SCALE_IOCTL,
            Some(request.as_ptr().cast()),
            size_of_val(&request) as u32,
            None,
            0,
            Some(&mut returned),
            None,
        )
    }
    .context("request primary remote IDD scale")?;
    Ok(scale)
}

/// Immutable identity of the device present at source startup. Validation only
/// enumerates this session's interface; it never opens or changes another one.
pub struct Session {
    id: u32,
    instance: Vec<u16>,
    path: Vec<u16>,
    initially_console: bool,
}

impl Session {
    pub fn current() -> Result<Self> {
        ensure!(
            std::env::var("COMPUTERNAME").as_deref() == Ok("ANYREMOTE-LAB"),
            "remote IDD control is restricted to the lab VM"
        );

        let mut session = 0;
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session)? };
        ensure!(session != 0, "remote IDD control requires a user session");
        let instance: Vec<u16> =
            format!("SWD\\REMOTEDISPLAYENUM\\ANYREMOTELAB_REMOTEIDD_V11&SESSIONID_{session:04X}\0")
                .encode_utf16()
                .collect();
        let path = interface_path(&instance, session)?;
        Ok(Self {
            id: session,
            instance,
            path,
            initially_console: unsafe { WTSGetActiveConsoleSessionId() } == session,
        })
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.initially_console || unsafe { WTSGetActiveConsoleSessionId() } != self.id,
            "remote session {} returned to the console",
            self.id
        );
        let path = interface_path(&self.instance, self.id)?;
        ensure!(
            path == self.path,
            "original remote IDD was replaced in session {}",
            self.id
        );
        Ok(())
    }
}

fn interface_path(instance: &[u16], session: u32) -> Result<Vec<u16>> {
    // Only retry a real PnP list-size race. There is no discovery polling timer.
    for _ in 0..3 {
        let mut length = 0;
        let status = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut length,
                &CONTROL_INTERFACE,
                PCWSTR(instance.as_ptr()),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        ensure!(
            status == CR_SUCCESS,
            "remote IDD interface size query failed: {}",
            status.0
        );
        ensure!(
            (2..=32768).contains(&length),
            "remote IDD is unavailable in session {session}; establish its remote session first"
        );

        let mut paths = vec![0_u16; length as usize];
        let status = unsafe {
            CM_Get_Device_Interface_ListW(
                &CONTROL_INTERFACE,
                PCWSTR(instance.as_ptr()),
                &mut paths,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if status == CR_BUFFER_SMALL {
            continue;
        }
        ensure!(
            status == CR_SUCCESS,
            "remote IDD interface query failed: {}",
            status.0
        );
        let entries: Vec<_> = paths
            .split(|unit| *unit == 0)
            .filter(|p| !p.is_empty())
            .collect();
        ensure!(
            entries.len() == 1,
            "expected one remote IDD in session {session}, found {}",
            entries.len()
        );
        let path: Vec<_> = entries[0].iter().copied().chain(Some(0)).collect();
        return Ok(path);
    }
    anyhow::bail!("remote IDD interface changed during discovery")
}

struct Callback(Box<dyn Fn()>);

/// A hidden top-level window receives display broadcasts, this session's WTS
/// notifications, and PnP interface notifications. It is never shown or focused.
pub struct Notifications {
    window: HWND,
    device: Option<HDEVNOTIFY>,
    session_registered: bool,
    _callback: Box<Callback>,
}

impl Notifications {
    pub fn new(changed: impl Fn() + 'static) -> Result<Self> {
        let instance = unsafe { GetModuleHandleW(None)? };
        let class = w!("AnyRemoteShellPreviewSessionEvents");
        let definition = WNDCLASSW {
            lpfnWndProc: Some(notification_window),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        unsafe {
            RegisterClassW(&definition);
        }
        let callback = Box::new(Callback(Box::new(changed)));
        let window = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!(""),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                Some((&*callback as *const Callback).cast()),
            )?
        };
        let mut guard = Self {
            window,
            device: None,
            session_registered: false,
            _callback: callback,
        };
        unsafe {
            WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION)?;
        }
        guard.session_registered = true;
        let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
            dbcc_classguid: CONTROL_INTERFACE,
            ..Default::default()
        };
        guard.device = Some(unsafe {
            RegisterDeviceNotificationW(
                HANDLE(window.0),
                (&filter as *const DEV_BROADCAST_DEVICEINTERFACE_W).cast(),
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )?
        });
        Ok(guard)
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        unsafe {
            if let Some(device) = self.device {
                let _ = UnregisterDeviceNotification(device);
            }
            if self.session_registered {
                let _ = WTSUnRegisterSessionNotification(self.window);
            }
            let _ = DestroyWindow(self.window);
        }
    }
}

unsafe extern "system" fn notification_window(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(l.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        if matches!(
            message,
            WM_DISPLAYCHANGE | WM_WTSSESSION_CHANGE | WM_DEVICECHANGE
        ) {
            let callback = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Callback;
            if !callback.is_null() {
                ((*callback).0)();
            }
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        DefWindowProcW(hwnd, message, w, l)
    }
}
