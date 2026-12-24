//! One authenticated exact-session connection controlled by the coordinator.
//! No RDP transport, generated licenses, or fake device handles.
//! All state transitions are tied to a protected immutable run identity.
#![allow(non_snake_case)]
use super::{Listener, OBJECTS, log_event};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Instant,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
};
use windows::Win32::Security::{
    GetTokenInformation, TOKEN_STATISTICS, TOKEN_USER, TokenSessionId, TokenStatistics, TokenUser,
};
use windows::Win32::Security::{LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
};
use windows::Win32::System::Memory::{LMEM_FIXED, LocalAlloc};
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, RemoteDesktop::*, Threading::*},
    },
    core::*,
};

use super::control::{Control, Handle as Event};
use crate::model::Signal;
#[path = "channel_observation.rs"]
mod channel_observation;
static ATTEMPT_CLAIMED: AtomicBool = AtomicBool::new(false);

// StartListen admits connections. A hot-loaded manager need not receive the
// service's earlier START notification. Its retirement is monotonic, so a late
// START cannot revive a listener from an ended manager generation.
pub(super) struct Lifetime(Event);
impl Lifetime {
    pub(super) fn new() -> Result<Arc<Self>> {
        // SAFETY: The event is owned by its wrapper; Windows synchronizes event creation and signaling.
        Ok(Arc::new(Self(Event(unsafe {
            CreateEventW(None, true, false, None)?
        }))))
    }
    pub(super) fn update(&self, state: WTS_RCM_SERVICE_STATE) -> Result<()> {
        if state == WTS_SERVICE_STOP {
            self.stop()?;
        }
        Ok(())
    }

    pub(super) fn stop(&self) -> Result<()> {
        // SAFETY: The owning COM object and worker retain the unnamed event.
        unsafe { SetEvent(self.0.0) }
    }

    #[cfg(test)]
    pub(super) fn is_stopped(&self) -> bool {
        // SAFETY: The test retains this lifetime and its event through the query.
        unsafe { WaitForSingleObject(self.0.0, 0) == WAIT_OBJECT_0 }
    }
}
fn token_user_sid(token: HANDLE) -> Result<String> {
    let mut bytes = 0;
    // SAFETY: The caller supplies a live token; the queried buffer is suitably aligned and sized before reading TOKEN_USER.
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut bytes);
    }
    if bytes == 0 || bytes > 65536 {
        return Err(E_ACCESSDENIED.into());
    }
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(std::mem::size_of::<usize>())];
    // SAFETY: The caller supplies a live token; the queried buffer is suitably aligned and sized before reading TOKEN_USER.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
        let result = sid.to_string();
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
        Ok(result?)
    }
}

fn validate_logon_token(control: &Control, token: HANDLE, connection: u64) -> Result<()> {
    let sid = token_user_sid(token)?;
    let mut session = 0u32;
    let mut statistics = TOKEN_STATISTICS::default();
    let mut bytes = 0;
    // SAFETY: The callback owns the borrowed token through this call. Both
    // fixed-size outputs are correctly aligned and GetTokenInformation is local.
    unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            Some((&mut session as *mut u32).cast()),
            std::mem::size_of_val(&session) as u32,
            &mut bytes,
        )?;
        GetTokenInformation(
            token,
            TokenStatistics,
            Some((&mut statistics as *mut TOKEN_STATISTICS).cast()),
            std::mem::size_of_val(&statistics) as u32,
            &mut bytes,
        )?;
    }
    let luid = (u64::from(statistics.AuthenticationId.HighPart as u32) << 32)
        | u64::from(statistics.AuthenticationId.LowPart);
    log_event(
        "Connection.LogonToken.AuthenticationId",
        connection,
        Some(session),
        Some(luid as i64),
    );
    if !control.config.matches_logon_token(session, &sid, luid) {
        return Err(E_ACCESSDENIED.into());
    }
    Ok(())
}

fn wait_for_connect(handles: &[HANDLE; 5], timeout_ms: u32) -> Result<()> {
    // Listener/manager retirement, revoke and controller death all precede
    // the explicit Connect request. There is no separate START notification gate.
    // SAFETY: The caller retains all five handles throughout the wait.
    let wait = unsafe { WaitForMultipleObjects(handles, false, timeout_ms) };
    match wait {
        value if value == WAIT_EVENT(WAIT_OBJECT_0.0 + 4) => Ok(()),
        WAIT_FAILED => Err(Error::from_thread()),
        WAIT_TIMEOUT => Err(HRESULT::from_win32(ERROR_TIMEOUT.0).into()),
        _ => Err(E_ABORT.into()),
    }
}

fn require_live(handles: &[HANDLE]) -> Result<()> {
    // SAFETY: The worker retains all cancellation handles throughout this query.
    match unsafe { WaitForMultipleObjects(handles, false, 0) } {
        WAIT_TIMEOUT => Ok(()),
        WAIT_FAILED => Err(Error::from_thread()),
        _ => Err(E_ABORT.into()),
    }
}

fn wait_for_logon(handles: &[HANDLE; 6]) -> Result<()> {
    // Cancellation and actual Close precede a simultaneously delivered logon.
    // SAFETY: The worker retains all six handles throughout this bounded wait.
    let wait = unsafe { WaitForMultipleObjects(handles, false, 45_000) };
    if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 5) {
        Ok(())
    } else if wait == WAIT_FAILED {
        Err(Error::from_thread())
    } else if wait == WAIT_TIMEOUT {
        Err(HRESULT::from_win32(ERROR_TIMEOUT.0).into())
    } else {
        Err(E_ABORT.into())
    }
}

/// A connection-relative clock; no protocol input has arrived at creation.
struct InputActivity {
    started: Instant,
    last_received_ms: AtomicU64,
}

impl InputActivity {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            last_received_ms: AtomicU64::new(0),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn received(&self) {
        self.last_received_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
    }

    fn idle_ms(&self) -> u64 {
        self.elapsed_ms()
            .saturating_sub(self.last_received_ms.load(Ordering::Relaxed))
    }
}

fn wait_for_activity_or_end(
    handles: &[HANDLE; 6],
    mut received: impl FnMut(),
) -> Result<WAIT_EVENT> {
    loop {
        // Cancellation and Close precede activity. The auto-reset activity
        // event coalesces bursts into one notification without a polling timer.
        // SAFETY: The caller retains every handle until this wait returns.
        let wait = unsafe { WaitForMultipleObjects(handles, false, INFINITE) };
        if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 5) {
            received();
        } else if wait == WAIT_FAILED {
            return Err(Error::from_thread());
        } else if (WAIT_OBJECT_0.0..WAIT_OBJECT_0.0 + 5).contains(&wait.0) {
            return Ok(wait);
        } else {
            return Err(E_UNEXPECTED.into());
        }
    }
}

// Bind reconnect and subsequent logon tokens to the SID returned by the real
// Windows authentication below, independent of account spelling.
struct Credentials(WTS_USER_CREDENTIAL, String);
struct ConnectionSettings(WRDS_CONNECTION_SETTINGS);
impl Drop for ConnectionSettings {
    fn drop(&mut self) {
        for unit in
            // SAFETY: The wrapper owns this allocation or initialized COM apartment; volatile writes stay within the password buffer.
            &mut unsafe { &mut self.0.WRdsConnectionSetting.WRdsConnectionSettings1 }
                .Password
        {
            // SAFETY: The wrapper owns this allocation or initialized COM apartment; volatile writes stay within the password buffer.
            unsafe {
                std::ptr::write_volatile(unit, 0);
            }
        }
    }
}
impl Drop for Credentials {
    fn drop(&mut self) {
        for unit in &mut self.0.Password {
            // SAFETY: The wrapper owns this allocation or initialized COM apartment; volatile writes stay within the password buffer.
            unsafe {
                std::ptr::write_volatile(unit, 0);
            }
        }
    }
}
fn credentials(control: &Control) -> Result<Credentials> {
    let encrypted =
        std::fs::read(&control.config.credential_file).map_err(|_| Error::from(E_ACCESSDENIED))?;
    if encrypted.is_empty() || encrypted.len() > 65536 {
        return Err(E_INVALIDARG.into());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: encrypted.len() as u32,
        pbData: encrypted.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: Input arrays remain live and terminated; Windows owns the decrypted allocation until its guard frees it.
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
    }
    struct Decrypted(CRYPT_INTEGER_BLOB);
    impl Drop for Decrypted {
        fn drop(&mut self) {
            // SAFETY: The wrapper owns this allocation or initialized COM apartment; volatile writes stay within the password buffer.
            unsafe {
                for i in 0..self.0.cbData as usize {
                    self.0.pbData.add(i).write_volatile(0);
                }
                let _ = LocalFree(Some(HLOCAL(self.0.pbData.cast())));
            }
        }
    }
    let clear = Decrypted(output);
    let mut value = Credentials(WTS_USER_CREDENTIAL::default(), String::new());
    if clear.0.cbData == 0
        || !clear.0.cbData.is_multiple_of(2)
        || clear.0.cbData as usize >= value.0.Password.len() * 2
    {
        return Err(E_INVALIDARG.into());
    }
    // SAFETY: The wrapper owns this allocation or initialized COM apartment; volatile writes stay within the password buffer.
    let bytes = unsafe { std::slice::from_raw_parts(clear.0.pbData, clear.0.cbData as usize) };
    for (dest, bytes) in value.0.Password.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *dest = u16::from_le_bytes(*bytes);
    }
    copy(&mut value.0.UserName, &control.config.user_name);
    copy(&mut value.0.Domain, &control.config.domain);
    // Enhanced reconnect must be gated by real Windows authentication, never
    // merely by possession of a user name or a session ID.
    let mut token = HANDLE::default();
    // SAFETY: The wrapper owns this allocation or initialized COM apartment; volatile writes stay within the password buffer.
    unsafe {
        LogonUserW(
            PCWSTR(value.0.UserName.as_ptr()),
            PCWSTR(value.0.Domain.as_ptr()),
            PCWSTR(value.0.Password.as_ptr()),
            LOGON32_LOGON_NETWORK,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )?;
    }
    let _token = Event(token);
    value.1 = token_user_sid(token)?;
    if value.1 != control.config.user_sid {
        return Err(E_ACCESSDENIED.into());
    }
    Ok(value)
}
struct WorkerGuard;
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

pub unsafe fn start(listener: *mut std::ffi::c_void, id: u64) {
    let control = super::module_directory()
        .ok_or_else(|| Error::from(E_ACCESSDENIED))
        .and_then(|path| Control::load(&path));
    let control = match control {
        Ok(control) => control,
        Err(error) => {
            log_event(
                "Controller.LoadFailed",
                id,
                None,
                Some(error.code().0 as i64),
            );
            return;
        }
    };
    let result = (|| -> Result<()> {
        // The listener owns its event before StartListen; an earlier concurrent
        // StopListen or destruction therefore cannot miss worker cancellation.
        // SAFETY: COM retains the listener through this callback.
        let lifetime = unsafe { &*listener.cast::<Listener>() }.lifetime.clone();
        let stop = &lifetime.0;
        let mut apartment = APTTYPE_CURRENT;
        let mut qualifier = APTTYPEQUALIFIER_NONE;
        // SAFETY: Retained MTA interfaces, owned event handles, and live local ABI buffers cover the native operation.
        unsafe {
            CoGetApartmentType(&mut apartment, &mut qualifier)?;
        }
        // The RDS callback has no registered marshaler. Only share it within MTA.
        if apartment != APTTYPE_MTA {
            return Err(RPC_E_WRONG_THREAD.into());
        }
        let callback = {
            // SAFETY: Retained MTA interfaces, owned event handles, and live local ABI buffers cover the native operation.
            let l = unsafe { &*listener.cast::<Listener>() };
            let guard = l.callback.lock().unwrap_or_else(|e| e.into_inner());
            let raw = guard.as_ref().ok_or(E_POINTER)?.0.as_ptr();
            // SAFETY: Retained MTA interfaces, owned event handles, and live local ABI buffers cover the native operation.
            unsafe { IWRdsProtocolListenerCallback::from_raw_borrowed(&raw) }
                .ok_or(E_POINTER)?
                .clone()
        };
        // SAFETY: Retained MTA interfaces, owned event handles, and live local ABI buffers cover the native operation.
        let service_lifetime = unsafe { &*listener.cast::<Listener>() }
            .service_lifetime
            .clone();
        require_live(&[stop.0, service_lifetime.0.0])?;
        // A loaded immutable run may authorize only one attempt, even if Windows
        // recreates its listener after that attempt retires.
        if ATTEMPT_CLAIMED.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // This service component is unloaded only by a service process reload.
        // Pin before creating an asynchronous Rust worker: its final thread
        // epilogue can run after the last COM reference has been released.
        let mut module = HMODULE::default();
        // SAFETY: FROM_ADDRESS treats this function address as an address inside
        // the current DLL. PIN keeps that module valid through thread teardown.
        unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                PCWSTR(start as *const () as *const u16),
                &mut module,
            )?;
        }
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        let raw_callback = callback.into_raw() as usize;
        let worker_control = control.clone();
        let spawn = std::thread::Builder::new()
            .name("anyremote-session-provider".into())
            .spawn(move || {
                let _guard = WorkerGuard;
                let stop = &lifetime.0;
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                        if let Err(error) =
                            // SAFETY: Retained MTA interfaces, owned event handles, and live local ABI buffers cover the native operation.
                            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
                        {
                            // SAFETY: Retained MTA interfaces, owned event handles, and live local ABI buffers cover the native operation.
                            unsafe {
                                drop(IWRdsProtocolListenerCallback::from_raw(
                                    raw_callback as *mut _,
                                ));
                            }
                            return Err(error);
                        }
                        struct Com;
                        impl Drop for Com {
                            fn drop(&mut self) {
                                // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                                unsafe {
                                    CoUninitialize();
                                }
                            }
                        }
                        let _com = Com;
                        // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                        let callback = unsafe {
                            IWRdsProtocolListenerCallback::from_raw(raw_callback as *mut _)
                        };
                        let control = &worker_control;
                        let waiting = [
                            stop.0,
                            service_lifetime.0.0,
                            control.revoke.0,
                            control.controller.0,
                            control.connect.0,
                        ];
                        log_event("Controller.Waiting", id, None, None);
                        // S owns the installation/consent deadlines. Before an
                        // explicit Connect there is no connection to time out;
                        // retirement, revoke or the exact S lifetime ends this wait.
                        wait_for_connect(&waiting, INFINITE)?;
                        control.validate_session(control.config.target_session_id)?;
                        let credential = match credentials(control) {
                            Ok(cred) => Some(Arc::new(cred)),
                            Err(error) => {
                                log_event(
                                    "Controller.CredentialsFailed",
                                    id,
                                    Some(control.config.target_session_id),
                                    Some(error.code().0 as i64),
                                );
                                return Err(error);
                            }
                        };
                        let closed =
                            // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                            Arc::new(Event(unsafe { CreateEventW(None, true, false, None) }?));
                        // SAFETY: The unnamed event is retained by worker and connection.
                        let logon =
                            Arc::new(Event(unsafe { CreateEventW(None, true, false, None)? }));
                        let input_activity = Arc::new(InputActivity::new());
                        OBJECTS.fetch_add(1, Ordering::SeqCst);
                        let connection: IWRdsProtocolConnection = Connection {
                            id,
                            closed: closed.clone(),
                            logon: logon.clone(),
                            credential,
                            control: worker_control.clone(),
                            session_id: AtomicU32::new(u32::MAX),
                            input_activity: input_activity.clone(),
                        }
                        .into();
                        let mut settings = ConnectionSettings(WRDS_CONNECTION_SETTINGS {
                            WRdsConnectionSettingLevel: WRDS_CONNECTION_SETTING_LEVEL_1,
                            ..Default::default()
                        });
                        // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                        let s = unsafe {
                            &mut settings.0.WRdsConnectionSetting.WRdsConnectionSettings1
                        };
                        s.HRes = 3840;
                        s.VRes = 2160;
                        s.ColorDepth = 32;
                        s.PerformanceFlags = WRDS_PERF_ENABLE_FONT_SMOOTHING;
                        s.fMouse = true;
                        s.ProtocolType = 3;
                        s.fInheritAutoLogon = true;
                        s.fDisableCtrlAltDel = true;
                        s.KeyboardLayout = 0x409;
                        s.KeyboardType = 4;
                        s.KeyboardFunctionKey = 12;
                        s.fNoAudioPlayback = true;
                        s.fDisableClip = true;
                        s.fDisableCdm = true;
                        s.fDisableCpm = true;
                        s.fDisablePNP = true;
                        let (descriptor, bytes) =
                            super::listener_security_descriptor().map_err(Error::from)?;
                        s.WRdsListenerSettings.WRdsListenerSettingLevel =
                            WRDS_LISTENER_SETTING_LEVEL_1;
                        // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                        let listener = unsafe {
                            &mut s
                                .WRdsListenerSettings
                                .WRdsListenerSetting
                                .WRdsListenerSettings1
                        };
                        listener.MaxProtocolListenerConnectionCount = 1;
                        listener.SecurityDescriptorSize = bytes;
                        listener.pSecurityDescriptor = descriptor.0.as_ptr().cast();
                        copy(&mut s.ProtocolName, "AnyRemote");
                        copy(&mut s.ClientName, "AnyRemote");
                        require_live(&waiting[..4])?;
                        log_event(
                            "Connection.OnConnected.Begin",
                            id,
                            Some(control.config.target_session_id),
                            None,
                        );
                        // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                        let callback = unsafe { callback.OnConnected(&connection, &settings.0) }?;
                        // OnConnected can synchronously outlive a stop request.
                        // Keep this check inside `ready`: once a callback exists,
                        // even cancellation must pass through BrokenConnection
                        // and the actual Close receipt path below.
                        let mut ready = require_live(&[
                            stop.0,
                            service_lifetime.0.0,
                            control.revoke.0,
                            control.controller.0,
                            closed.0,
                        ])
                        .and_then(|()| {
                            // SAFETY: This worker retains the MTA callback and
                            // does not run under a provider callback frame.
                            unsafe { callback.OnReady() }
                        })
                        .and_then(|()| {
                            wait_for_logon(&[
                                stop.0,
                                service_lifetime.0.0,
                                control.revoke.0,
                                control.controller.0,
                                closed.0,
                                logon.0,
                            ])?;
                            // This worker does not hold a provider callback frame.
                            // The LogonNotify callback only signals and returns;
                            // it never waits for this WTS query to complete.
                            control.validate_session(control.config.target_session_id)?;
                            control.require_callback_session(control.config.target_session_id)?;
                            require_live(&[
                                stop.0,
                                service_lifetime.0.0,
                                control.revoke.0,
                                control.controller.0,
                                closed.0,
                            ])?;
                            control.signal(Signal::Ready)
                        });
                        if ready.is_ok() {
                            let waiting = [
                                stop.0,
                                service_lifetime.0.0,
                                control.revoke.0,
                                control.controller.0,
                                closed.0,
                                control.input_activity.0,
                            ];
                            let wait = wait_for_activity_or_end(&waiting, || {
                                input_activity.received();
                            });
                            match wait {
                                Ok(wait) => log_event(
                                    "Connection.EndRequested",
                                    id,
                                    None,
                                    Some(wait.0 as i64),
                                ),
                                Err(error) => ready = Err(error),
                            }
                        }
                        // BrokenConnection is a request. Only the separate Close callback proves retirement.
                        // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                        if unsafe { WaitForSingleObject(closed.0, 0) } != WAIT_OBJECT_0 {
                            // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                            unsafe {
                                callback.BrokenConnection(0, 0)?;
                            }
                            // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
                            if unsafe { WaitForSingleObject(closed.0, 30_000) } != WAIT_OBJECT_0 {
                                return Err(HRESULT::from_win32(ERROR_TIMEOUT.0).into());
                            }
                        }
                        ready
                    }))
                    .unwrap_or_else(|_| Err(E_UNEXPECTED.into()));
                let failed = result.is_err();
                log_event(
                    "Worker.End",
                    id,
                    None,
                    Some(result.err().map(|e| e.code().0 as i64).unwrap_or(0)),
                );
                if failed {
                    let _ = worker_control.signal(Signal::Failed);
                }
            });
        if spawn.is_err() {
            // SAFETY: The MTA callback reference and owned kernel handles remain live; ABI buffers are initialized for the selected settings level.
            unsafe {
                drop(IWRdsProtocolListenerCallback::from_raw(
                    raw_callback as *mut _,
                ));
            }
            drop(WorkerGuard);
            return Err(E_OUTOFMEMORY.into());
        }
        Ok(())
    })();
    if let Err(error) = result {
        log_event(
            "Listener.StartFailed",
            id,
            None,
            Some(error.code().0 as i64),
        );
        let _ = control.signal(Signal::Failed);
    }
}
fn copy<const N: usize>(out: &mut [u16; N], s: &str) {
    for (dest, src) in out.iter_mut().take(N - 1).zip(s.encode_utf16()) {
        *dest = src;
    }
}
fn missing<T>() -> Result<T> {
    Err(E_NOTIMPL.into())
}
#[implement(
    IWRdsProtocolConnection,
    IWRdsWddmIddProps,
    IWRdsWddmIddProps1,
    IWRdsEnhancedFastReconnectArbitrator
)]
struct Connection {
    id: u64,
    closed: Arc<Event>,
    logon: Arc<Event>,
    credential: Option<Arc<Credentials>>,
    control: Arc<Control>,
    session_id: AtomicU32,
    input_activity: Arc<InputActivity>,
}
impl Drop for Connection {
    fn drop(&mut self) {
        log_event("Connection.Drop", self.id, None, None);
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}
impl Connection_Impl {
    fn event(&self, name: &'static str) {
        log_event(name, self.id, None, None);
    }
}
impl IWRdsProtocolConnection_Impl for Connection_Impl {
    fn GetLogonErrorRedirector(&self) -> Result<IWRdsProtocolLogonErrorRedirector> {
        self.event("Connection.GetLogonErrorRedirector");
        missing()
    }
    fn AcceptConnection(&self) -> Result<()> {
        self.event("Connection.AcceptConnection");
        Ok(())
    }
    fn GetClientData(&self, p: *mut WTS_CLIENT_DATA) -> Result<()> {
        self.event("Connection.GetClientData");
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        let mut d = WTS_CLIENT_DATA {
            fInheritAutoLogon: self.credential.is_some().into(),
            fEnableWindowsKey: true,
            HRes: 3840,
            VRes: 2160,
            ColorDepth: 32,
            // Windows consumes this again during reconnect/logon, in addition
            // to the initial WRDS connection settings.
            PerformanceFlags: WRDS_PERF_ENABLE_FONT_SMOOTHING,
            fMouse: true,
            KeyboardLayout: 0x409,
            KeyboardType: 4,
            KeyboardFunctionKey: 12,
            fNoAudioPlayback: true,
            fDisableClip: true,
            fDisableCdm: true,
            fDisableCpm: true,
            fDisablePNP: true,
            ..Default::default()
        };
        copy(&mut d.ProtocolName, "AnyRemote");
        copy(&mut d.ClientName, "AnyRemote");
        if let Some(credentials) = self.credential.as_ref() {
            d.UserName = credentials.0.UserName;
            d.Domain = credentials.0.Domain;
            d.Password = credentials.0.Password;
        }
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            p.write(d);
        }
        Ok(())
    }
    fn GetClientMonitorData(&self, n: *mut u32, p: *mut u32) -> Result<()> {
        self.event("Connection.GetClientMonitorData");
        if n.is_null() || p.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            n.write(1);
            p.write(0);
        }
        Ok(())
    }
    fn GetUserCredentials(&self, p: *mut WTS_USER_CREDENTIAL) -> Result<()> {
        self.event("Connection.GetUserCredentials");
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            p.write_bytes(0, 1);
        }
        let Some(credentials) = self.credential.as_ref() else {
            return missing();
        };
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            p.write(credentials.0);
        }
        Ok(())
    }
    fn GetLicenseConnection(&self) -> Result<IWRdsProtocolLicenseConnection> {
        self.event("Connection.GetLicenseConnection");
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        Ok(License { id: self.id }.into())
    }
    fn AuthenticateClientToSession(&self, p: *mut WTS_SESSION_ID) -> Result<()> {
        self.event("Connection.AuthenticateClientToSession.Default");
        if !p.is_null() {
            // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
            unsafe {
                p.write_bytes(0, 1);
            }
        }
        missing()
    }
    fn NotifySessionId(&self, p: *const WTS_SESSION_ID, _: HANDLE_PTR) -> Result<()> {
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: Windows supplies a complete WTS_SESSION_ID and the pointer is non-null.
        let session = unsafe { (*p).SessionId };
        if let Err(err) = self.control.require_callback_session(session) {
            log_event(
                "Connection.NotifySessionId.Rejected",
                self.id,
                Some(session),
                Some(err.code().0 as i64),
            );
            return Err(err);
        }
        log_event("Connection.NotifySessionId", self.id, Some(session), None);
        Ok(())
    }
    fn GetInputHandles(
        &self,
        k: *mut HANDLE_PTR,
        m: *mut HANDLE_PTR,
        b: *mut HANDLE_PTR,
    ) -> Result<()> {
        // The provider supplies no kernel input handles. The authorized host in
        // the target user session injects input through its session input path;
        // this connection does not borrow devices from the console session.
        self.event("Connection.GetInputHandles.Absent");
        if k.is_null() || m.is_null() || b.is_null() {
            return Err(E_POINTER.into());
        }
        for p in [k, m, b] {
            if !p.is_null() {
                // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
                unsafe {
                    p.write(HANDLE_PTR(0));
                }
            }
        }
        Ok(())
    }
    fn GetVideoHandle(&self) -> Result<HANDLE_PTR> {
        self.event("Connection.GetVideoHandle.Idd");
        Ok(HANDLE_PTR(0))
    }
    fn ConnectNotify(&self, s: u32) -> Result<()> {
        if let Err(err) = self.control.require_callback_session(s) {
            log_event(
                "Connection.ConnectNotify.Rejected",
                self.id,
                Some(s),
                Some(err.code().0 as i64),
            );
            return Err(err);
        }
        log_event("Connection.ConnectNotify", self.id, Some(s), None);
        Ok(())
    }
    fn IsUserAllowedToLogon(
        &self,
        session: u32,
        token: HANDLE_PTR,
        domain: &PCWSTR,
        user: &PCWSTR,
    ) -> Result<()> {
        log_event(
            "Connection.IsUserAllowedToLogon",
            self.id,
            Some(session),
            None,
        );
        self.control.require_callback_session(session)?;
        if self.credential.is_none() || token.0 == 0 || domain.is_null() || user.is_null() {
            return Err(E_ACCESSDENIED.into());
        }
        if token_user_sid(HANDLE(token.0 as *mut _))?
            != self.credential.as_ref().ok_or(E_ACCESSDENIED)?.1
        {
            return Err(E_ACCESSDENIED.into());
        }
        // Bind the authenticated token and explicit account to the immutable run.
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        if !unsafe { domain.to_string()? }.eq_ignore_ascii_case(&self.control.config.domain)
            // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
            || !unsafe { user.to_string()? }.eq_ignore_ascii_case(&self.control.config.user_name)
        {
            return Err(E_ACCESSDENIED.into());
        }
        Ok(())
    }
    fn SessionArbitrationEnumeration(
        &self,
        _: HANDLE_PTR,
        _: BOOL,
        _: *mut u32,
        n: *mut u32,
    ) -> Result<()> {
        self.event("Connection.SessionArbitration.Default");
        if !n.is_null() {
            // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
            unsafe {
                n.write(0);
            }
        }
        missing()
    }
    fn LogonNotify(
        &self,
        token: HANDLE_PTR,
        _: &PCWSTR,
        _: &PCWSTR,
        p: *const WTS_SESSION_ID,
        _: *mut WRDS_CONNECTION_SETTINGS,
    ) -> Result<()> {
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        let session = unsafe { (*p).SessionId };
        if let Err(err) = self.control.require_callback_session(session) {
            log_event(
                "Connection.LogonNotify.Rejected",
                self.id,
                Some(session),
                Some(err.code().0 as i64),
            );
            return Err(err);
        }
        if token.0 == 0 {
            self.event("Connection.LogonToken.Absent");
            return Err(E_ACCESSDENIED.into());
        }
        validate_logon_token(&self.control, HANDLE(token.0 as *mut _), self.id)?;
        self.session_id.store(session, Ordering::Release);
        log_event("Connection.LogonNotify", self.id, Some(session), None);
        // SAFETY: This internal event is retained by the worker; the callback
        // returns immediately and never waits for its external WTS validation.
        unsafe { SetEvent(self.logon.0) }
    }
    fn PreDisconnect(&self, r: u32) -> Result<()> {
        self.session_id.store(u32::MAX, Ordering::Release);
        log_event("Connection.PreDisconnect", self.id, None, Some(r as i64));
        Ok(())
    }
    fn DisconnectNotify(&self) -> Result<()> {
        self.event("Connection.DisconnectNotify");
        Ok(())
    }
    fn Close(&self) -> Result<()> {
        self.session_id.store(u32::MAX, Ordering::Release);
        self.event("Connection.Close");
        // Only this native callback writes completion proof. Retaining the file
        // handle avoids reopening under RPC impersonation; flush precedes both
        // notifications so recovery remains possible after every handle closes.
        self.control
            .receipt
            .closed()
            .map_err(super::control::io_error)?;
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            SetEvent(self.closed.0)?;
        }
        // Preserve a late native close observation even if the worker's bounded
        // close wait already reported Failed. Done always means Close occurred.
        self.control.signal(Signal::Done)
    }
    fn GetProtocolStatus(&self, p: *mut WTS_PROTOCOL_STATUS) -> Result<()> {
        self.event("Connection.GetProtocolStatus");
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            p.write_bytes(0, 1);
        }
        Ok(())
    }
    fn GetLastInputTime(&self) -> Result<u64> {
        // The fixed worker consumes the authorized host's activity notification.
        // This callback performs no WTS query and never waits for the worker.
        let idle = self.input_activity.idle_ms();
        log_event(
            "Connection.GetLastInputTime",
            self.id,
            None,
            Some(idle.min(i64::MAX as u64) as i64),
        );
        Ok(idle)
    }
    fn SetErrorInfo(&self, e: u32) -> Result<()> {
        log_event("Connection.SetErrorInfo", self.id, None, Some(e as i64));
        Ok(())
    }
    fn CreateVirtualChannel(&self, endpoint: &PCSTR, is_static: BOOL, _: u32) -> Result<usize> {
        // Windows documents a valid NUL-terminated input string for the duration
        // of this callback. Only an active, non-revoked session matching the
        // authorized target session and owner SID may connect to the host pipe.
        // SAFETY: the COM caller supplies that string; null is handled before
        // reading, and matching stops at the first differing byte (at most 17).
        unsafe {
            channel_observation::dispatch(
                *endpoint,
                is_static,
                || {
                    channel_observation::Snapshot::read(
                        &self.logon,
                        &self.closed,
                        &self.control.revoke,
                        &self.control.controller,
                        &self.session_id,
                        self.control.config.target_session_id,
                    )
                },
                |snapshot| {
                    log_event(
                        channel_observation::CALLBACK,
                        self.id,
                        Some(self.control.config.target_session_id),
                        Some(i64::from(snapshot.bits())),
                    )
                },
                || {
                    let pipe = self.control.config.webauthn_pipe_name();
                    let handle = channel_observation::open_for_wts(
                        &pipe,
                        self.control.config.target_session_id,
                        &self.control.config.user_sid,
                    )?;
                    log_event(
                        channel_observation::OPENED_CALLBACK,
                        self.id,
                        Some(self.control.config.target_session_id),
                        None,
                    );
                    Ok(handle)
                },
            )
        }
    }
    fn QueryProperty(
        &self,
        query: &GUID,
        _: u32,
        n: u32,
        _: *const WTS_PROPERTY_VALUE,
        out: *mut WTS_PROPERTY_VALUE,
    ) -> Result<()> {
        if self.credential.is_some()
            && (*query == PROPERTY_TYPE_GET_FAST_RECONNECT
                || *query == PROPERTY_TYPE_GET_FAST_RECONNECT_USER_SID)
        {
            if out.is_null() || n != 1 {
                return Err(E_INVALIDARG.into());
            }
            let mut value = WTS_PROPERTY_VALUE::default();
            if *query == PROPERTY_TYPE_GET_FAST_RECONNECT {
                self.event("Connection.EnhancedReconnect.Enabled");
                value.Type = WTS_VALUE_TYPE_ULONG as u16;
                value.u.ulVal = 2;
            } else {
                self.event("Connection.EnhancedReconnect.UserSid");
                let sid: Vec<u16> = self
                    .credential
                    .as_ref()
                    .ok_or(E_ACCESSDENIED)?
                    .1
                    .encode_utf16()
                    .chain(Some(0))
                    .collect();
                // SAFETY: The validated COM output and LocalAlloc-owned UTF-16 buffer have the required sizes.
                let allocation = unsafe { LocalAlloc(LMEM_FIXED, sid.len() * 2)? };
                // SAFETY: The validated COM output and LocalAlloc-owned UTF-16 buffer have the required sizes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        sid.as_ptr(),
                        allocation.0.cast::<u16>(),
                        sid.len(),
                    );
                }
                value.Type = WTS_VALUE_TYPE_STRING as u16;
                value.u.strVal = WTS_PROPERTY_VALUE_0_0 {
                    size: sid.len() as u32,
                    pstrVal: PWSTR(allocation.0.cast()),
                };
            }
            // SAFETY: The validated COM output and LocalAlloc-owned UTF-16 buffer have the required sizes.
            unsafe {
                out.write(value);
            }
            return Ok(());
        }
        log_event(
            &format!("Connection.QueryProperty.Unimplemented.{query:?}"),
            self.id,
            None,
            None,
        );
        missing()
    }
    fn GetShadowConnection(&self) -> Result<IWRdsProtocolShadowConnection> {
        missing()
    }
    fn NotifyCommandProcessCreated(&self, s: u32) -> Result<()> {
        log_event(
            "Connection.NotifyCommandProcessCreated",
            self.id,
            Some(s),
            None,
        );
        Ok(())
    }
}

impl IWRdsEnhancedFastReconnectArbitrator_Impl for Connection_Impl {
    fn GetSessionForEnhancedFastReconnect(&self, sessions: *const i32, count: u32) -> Result<i32> {
        self.event("Connection.EnhancedReconnect.Arbitrate");
        if self.credential.is_none() || sessions.is_null() || count == 0 || count > 4096 {
            return Err(E_ACCESSDENIED.into());
        }
        self.control
            .require_callback_session(self.control.config.target_session_id)?;
        // SAFETY: Windows supplies count valid candidate IDs; count is bounded and the pointer was checked.
        let candidates = unsafe { std::slice::from_raw_parts(sessions, count as usize) };
        let session =
            crate::model::select_session(self.control.config.target_session_id, candidates)
                .ok_or(E_ACCESSDENIED)?;
        log_event(
            "Connection.EnhancedReconnect.Selected",
            self.id,
            Some(session as u32),
            None,
        );
        Ok(session)
    }
}

#[implement(IWRdsProtocolLicenseConnection)]
struct License {
    id: u64,
}
impl Drop for License {
    fn drop(&mut self) {
        log_event("License.Drop", self.id, None, None);
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}
impl IWRdsProtocolLicenseConnection_Impl for License_Impl {
    fn RequestLicensingCapabilities(
        &self,
        p: *mut WTS_LICENSE_CAPABILITIES,
        n: *mut u32,
    ) -> Result<()> {
        log_event("License.RequestCapabilities", self.id, None, None);
        if p.is_null() || n.is_null() {
            return Err(E_POINTER.into());
        }
        let required = std::mem::size_of::<WTS_LICENSE_CAPABILITIES>() as u32;
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        let supplied = unsafe { n.read() };
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            n.write(required);
        }
        if supplied < required {
            return Err(HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0).into());
        }
        // Advertise the diagnostic client's proposed negotiation format only.
        // Only the server's documented valid-client status is accepted below;
        // license issuance and full license exchange remain unsupported.
        let mut capabilities = WTS_LICENSE_CAPABILITIES {
            KeyExchangeAlg: WTS_KEY_EXCHANGE_ALG_RSA,
            ProtocolVer: WTS_LICENSE_PROTOCOL_VERSION | WTS_LICENSE_PREAMBLE_VERSION,
            CertType: WTS_CERT_TYPE_X509,
            ..Default::default()
        };
        let name: Vec<u8> = "AnyRemote\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        capabilities.cbClientName = name.len() as u32;
        capabilities.rgbClientName[..name.len()].copy_from_slice(&name);
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            p.write(capabilities);
        }
        Ok(())
    }
    fn SendClientLicense(&self, p: *const u8, n: u32) -> Result<()> {
        log_event(
            "License.SendClientLicense.Length",
            self.id,
            None,
            Some(n as i64),
        );
        if p.is_null() || !(4..=65_535).contains(&n) {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: Windows supplies n readable bytes; pointer and bounded size were checked.
        let bytes = unsafe { std::slice::from_raw_parts(p, n as usize) };
        log_event(
            "License.SendClientLicense.Type",
            self.id,
            None,
            Some(bytes[0] as i64),
        );
        // MS-RDPELE: a personal terminal server may end licensing with the
        // server-issued STATUS_VALID_CLIENT / ST_NO_TRANSITION message. Accept
        // that exact well-formed status only; other licensing flows remain errors.
        if valid_client_status(bytes) {
            log_event("License.ServerValidClient", self.id, None, None);
            return Ok(());
        }
        missing()
    }
    fn RequestClientLicense(&self, _: *const u8, _: u32, _: *mut u8, n: *mut u32) -> Result<()> {
        log_event(
            "License.RequestClientLicense.Unimplemented",
            self.id,
            None,
            None,
        );
        if !n.is_null() {
            // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
            unsafe {
                n.write(0);
            }
        }
        missing()
    }
    fn ProtocolComplete(&self, v: u32) -> Result<()> {
        log_event("License.ProtocolComplete", self.id, None, Some(v as i64));
        Ok(())
    }
}
fn valid_client_status(b: &[u8]) -> bool {
    if b.len() < 16 || b[0] != 0xff || b[1] & 0x0f != 3 || b[1] & 0x70 != 0 {
        return false;
    }
    let u16_at = |i| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |i| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    usize::from(u16_at(2)) == b.len()
        && u32_at(4) == 7
        && u32_at(8) == 2
        && u16_at(12) == 4
        && usize::from(u16_at(14)) + 16 == b.len()
}
impl IWRdsWddmIddProps_Impl for Connection_Impl {
    fn GetHardwareId(&self, p: &PCWSTR, n: u32) -> Result<()> {
        self.event("Display.GetHardwareId");
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        let name: Vec<u16> = "AnyRemote_RemoteDisplay\0".encode_utf16().collect();
        if n < name.len() as u32 {
            if n > 0 {
                // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
                unsafe {
                    (p.0 as *mut u16).write(0);
                }
            }
            return Err(HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0).into());
        }
        // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
        unsafe {
            std::ptr::copy_nonoverlapping(name.as_ptr(), p.0 as *mut u16, name.len());
        }
        Ok(())
    }
    fn OnDriverLoad(&self, s: u32, handle: HANDLE_PTR) -> Result<()> {
        log_event("Display.OnDriverLoad", self.id, Some(s), None);
        // This callback transfers ownership. Session display control opens its own handle.
        if handle.0 != 0 {
            // SAFETY: Windows supplies valid COM ABI pointers; null and size checks precede access and local resources remain live.
            unsafe {
                CloseHandle(HANDLE(handle.0 as *mut _))?;
            }
        }
        self.control.require_callback_session(s)?;
        self.control.signal(Signal::DisplayReady)
    }
    fn OnDriverUnload(&self, s: u32) -> Result<()> {
        log_event("Display.OnDriverUnload", self.id, Some(s), None);
        Ok(())
    }
    fn EnableWddmIdd(&self, e: BOOL) -> Result<()> {
        log_event("Display.EnableWddmIdd", self.id, None, Some(e.0 as i64));
        Ok(())
    }
}

impl IWRdsWddmIddProps1_Impl for Connection_Impl {
    fn GetHardwareId(&self, p: &PCWSTR, n: u32) -> Result<()> {
        self.event("Display1.GetHardwareId");
        IWRdsWddmIddProps_Impl::GetHardwareId(self, p, n)
    }
    fn OnDriverLoad(&self, s: u32, instance: &PCWSTR) -> Result<()> {
        if instance.is_null() {
            return Err(E_POINTER.into());
        }
        // The newer SDK interface supplies a device instance instead of opening
        // a legacy driver interface. Frame transport is independent of that handle.
        log_event("Display1.OnDriverLoad", self.id, Some(s), None);
        self.control.require_callback_session(s)?;
        self.control.signal(Signal::DisplayReady)?;
        Ok(())
    }
    fn OnDriverUnload(&self, s: u32) -> Result<()> {
        log_event("Display1.OnDriverUnload", self.id, Some(s), None);
        Ok(())
    }
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;
