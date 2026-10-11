//! One administrator-triggered connection-sequence probe in ANYREMOTE-LAB.
//! No RDP transport, generated licenses, or fake device handles. Authentication
//! and the longer interactive demo require separate administrator-owned events.
#![allow(non_snake_case)]
use super::{Listener, OBJECTS, log_event};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_USER, TokenUser};
use windows::Win32::Security::{LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW};
use windows::Win32::System::Memory::{LMEM_FIXED, LocalAlloc};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::{
    Win32::{
        Foundation::*,
        System::{Com::*, RemoteDesktop::*, Threading::*},
    },
    core::*,
};

struct Event(HANDLE);
// Kernel synchronization handles can be held/waited from any thread. Mutex
// ownership itself is released only by the thread whose wait acquired it.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
static WORKERS: Mutex<BTreeMap<u64, Arc<Event>>> = Mutex::new(BTreeMap::new());

// Only the elevated lab controller creates this protected, initially owned
// mutex. Its owner thread releases it during normal cleanup; process/thread
// failure makes it abandoned. Both are kernel events, with no heartbeat timer.
fn controller_lifetime() -> Result<Option<Event>> {
    let handle = unsafe {
        OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE,
            false,
            w!("Global\\AnyRemoteLab-RdsControllerLifetime-v11"),
        )
    };
    let handle = match handle {
        Ok(handle) => Event(handle),
        Err(error) if error.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    match unsafe { WaitForSingleObject(handle.0, 0) } {
        WAIT_TIMEOUT => Ok(Some(handle)),
        WAIT_OBJECT_0 | WAIT_ABANDONED => {
            unsafe { ReleaseMutex(handle.0)? };
            Err(E_ABORT.into())
        }
        WAIT_FAILED => Err(Error::from_thread()),
        _ => Err(E_UNEXPECTED.into()),
    }
}

fn connection_wait_limit(interactive: bool, controlled: bool) -> u32 {
    if controlled {
        INFINITE
    } else if interactive {
        3_600_000
    } else {
        30_000
    }
}

fn controller_ended(wait: WAIT_EVENT, index: usize, controller: &Event) -> Result<bool> {
    if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + index as u32)
        || wait == WAIT_EVENT(WAIT_ABANDONED.0 + index as u32)
    {
        // A successful/abandoned wait transfers ownership to this worker.
        unsafe { ReleaseMutex(controller.0)? };
        Ok(true)
    } else {
        Ok(false)
    }
}

// SCM's Running status can precede the protocol manager's own START callback.
// Scope readiness to this manager instance, so a previous service generation
// cannot release a new listener early.
pub(super) struct ServiceReady(Event);
impl ServiceReady {
    pub(super) fn new() -> Result<Arc<Self>> {
        Ok(Arc::new(Self(Event(unsafe {
            CreateEventW(None, true, false, None)?
        }))))
    }
    pub(super) fn update(&self, state: WTS_RCM_SERVICE_STATE) -> Result<()> {
        unsafe {
            if state == WTS_SERVICE_START {
                SetEvent(self.0.0)
            } else {
                ResetEvent(self.0.0)
            }
        }
    }
    fn wait(&self, stop: &Event, deadline_ms: u32) -> bool {
        (unsafe { WaitForMultipleObjects(&[stop.0, self.0.0], false, deadline_ms) })
            == WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
    }
}
fn token_user_sid(token: HANDLE) -> Result<String> {
    let mut bytes = 0;
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut bytes);
    }
    if bytes == 0 || bytes > 65536 {
        return Err(E_ACCESSDENIED.into());
    }
    let mut buffer = vec![0usize; (bytes as usize).div_ceil(std::mem::size_of::<usize>())];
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

// Bind reconnect and subsequent logon tokens to the SID returned by the real
// Windows authentication below. A freshly provisioned lab has a different SID.
struct Credentials(WTS_USER_CREDENTIAL, String);
struct ConnectionSettings(WRDS_CONNECTION_SETTINGS);
impl Drop for ConnectionSettings {
    fn drop(&mut self) {
        for unit in
            &mut unsafe { &mut self.0.WRdsConnectionSetting.WRdsConnectionSettings1 }.Password
        {
            unsafe {
                std::ptr::write_volatile(unit, 0);
            }
        }
    }
}
impl Drop for Credentials {
    fn drop(&mut self) {
        for unit in &mut self.0.Password {
            unsafe {
                std::ptr::write_volatile(unit, 0);
            }
        }
    }
}
fn credentials() -> Result<Credentials> {
    let encrypted = std::fs::read(r"C:\ProgramData\AnyRemoteLabSession\credential.bin")
        .map_err(|_| Error::from(E_ACCESSDENIED))?;
    if encrypted.is_empty() || encrypted.len() > 65536 {
        return Err(E_INVALIDARG.into());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: encrypted.len() as u32,
        pbData: encrypted.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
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
    let bytes = unsafe { std::slice::from_raw_parts(clear.0.pbData, clear.0.cbData as usize) };
    for (dest, bytes) in value.0.Password.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *dest = u16::from_le_bytes(*bytes);
    }
    copy(&mut value.0.UserName, "AnyRemoteLab");
    copy(&mut value.0.Domain, "ANYREMOTE-LAB");
    // Enhanced reconnect must be gated by real Windows authentication, never
    // merely by possession of a user name or a session ID.
    let mut token = HANDLE::default();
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
    Ok(value)
}
struct WorkerGuard(u64);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        WORKERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}
fn complete() {
    unsafe {
        if let Ok(event) = OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            w!("Global\\AnyRemoteLab-RdsDone-v10"),
        ) {
            let _ = SetEvent(event);
            let _ = CloseHandle(event);
        }
    }
}
pub fn stop(id: u64) {
    if let Some(e) = WORKERS.lock().unwrap_or_else(|e| e.into_inner()).get(&id) {
        unsafe {
            let _ = SetEvent(e.0);
        }
    }
}

pub unsafe fn start(listener: *mut std::ffi::c_void, id: u64) {
    if std::env::var("COMPUTERNAME").as_deref() != Ok("ANYREMOTE-LAB") {
        return;
    }
    let result = (|| -> Result<()> {
        // The elevated runner creates this event with a protected DACL before
        // registering the DLL. Without it the feature remains passive.
        let trigger = Arc::new(Event(unsafe {
            OpenEventW(
                SYNCHRONIZATION_ACCESS_RIGHTS(0x00100000),
                false,
                w!("Global\\AnyRemoteLab-RdsConnect-v10"),
            )
        }?));
        let stop = Arc::new(Event(unsafe { CreateEventW(None, true, false, None) }?));
        let mut apartment = APTTYPE_CURRENT;
        let mut qualifier = APTTYPEQUALIFIER_NONE;
        unsafe {
            CoGetApartmentType(&mut apartment, &mut qualifier)?;
        }
        log_event("Lab.Callback.Apartment", id, None, Some(apartment.0 as i64));
        // All MTA threads in this process share one apartment. No proxy is needed
        // between them. The service interface has no registered COM marshaler;
        // refuse other apartment types rather than passing it across apartments.
        if apartment != APTTYPE_MTA {
            return Err(RPC_E_WRONG_THREAD.into());
        }
        let callback = {
            let l = unsafe { &*listener.cast::<Listener>() };
            let guard = l.callback.lock().unwrap_or_else(|e| e.into_inner());
            let raw = guard
                .as_ref()
                .ok_or_else(|| Error::from(E_POINTER))?
                .0
                .as_ptr();
            let callback = unsafe { IWRdsProtocolListenerCallback::from_raw_borrowed(&raw) }
                .ok_or_else(|| Error::from(E_POINTER))?;
            callback.clone()
        };
        let service_ready = unsafe { &*listener.cast::<Listener>() }
            .service_ready
            .clone();
        let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        if workers.contains_key(&id) {
            return Err(E_UNEXPECTED.into());
        }
        workers.insert(id, stop.clone());
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        let raw_callback = callback.into_raw() as usize;
        let spawn = std::thread::Builder::new()
            .name("rds-lab-connection".into())
            .spawn(move || {
                let _guard = WorkerGuard(id);
                let mut attempted = false;
                let result = (|| -> Result<()> {
                    if let Err(error) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() } {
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
                            unsafe {
                                CoUninitialize();
                            }
                        }
                    }
                    let _com = Com;
                    let callback =
                        unsafe { IWRdsProtocolListenerCallback::from_raw(raw_callback as *mut _) };
                    log_event("Lab.WaitingForTrigger", id, None, None);
                    let wait =
                        unsafe { WaitForMultipleObjects(&[stop.0, trigger.0], false, 45_000) };
                    if wait != WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
                        return Ok(());
                    }
                    if !service_ready.wait(&stop, 45_000) {
                        return Ok(());
                    }
                    let closed = Arc::new(Event(unsafe { CreateEventW(None, true, false, None) }?));
                    let authenticate = unsafe {
                        OpenEventW(
                            SYNCHRONIZATION_SYNCHRONIZE,
                            false,
                            w!("Global\\AnyRemoteLab-RdsAuthenticate-v11"),
                        )
                    }
                    .map(|h| {
                        let event = Event(h);
                        unsafe { WaitForSingleObject(event.0, 0) == WAIT_OBJECT_0 }
                    })
                    .unwrap_or(false);
                    // Load once on the service worker. Windows may call connection
                    // methods while impersonating a more restricted RPC caller.
                    let credential = if authenticate {
                        Some(Arc::new(credentials()?))
                    } else {
                        None
                    };
                    let demo_stop = if authenticate {
                        unsafe {
                            OpenEventW(
                                SYNCHRONIZATION_SYNCHRONIZE,
                                false,
                                w!("Global\\AnyRemoteLab-RdsDemoStop-v11"),
                            )
                        }
                        .ok()
                        .map(Event)
                    } else {
                        None
                    };
                    let lifetime = if demo_stop.is_some() {
                        controller_lifetime()?
                    } else {
                        None
                    };
                    log_event(
                        "Lab.Connection.ControllerLifetime",
                        id,
                        None,
                        Some(i64::from(lifetime.is_some())),
                    );
                    OBJECTS.fetch_add(1, Ordering::SeqCst);
                    let connection: IWRdsProtocolConnection = Connection {
                        id,
                        closed: closed.clone(),
                        credential: credential.clone(),
                        session_id: AtomicU32::new(u32::MAX),
                    }
                    .into();
                    let mut settings = ConnectionSettings(WRDS_CONNECTION_SETTINGS {
                        WRdsConnectionSettingLevel: WRDS_CONNECTION_SETTING_LEVEL_1,
                        ..Default::default()
                    });
                    let s =
                        unsafe { &mut settings.0.WRdsConnectionSetting.WRdsConnectionSettings1 };
                    s.HRes = 1280;
                    s.VRes = 720;
                    s.ColorDepth = 32;
                    // Zero disables smoothing for the remote session even when
                    // the user's persistent desktop preference enables it.
                    s.PerformanceFlags = WRDS_PERF_ENABLE_FONT_SMOOTHING;
                    s.fMouse = true;
                    // This is an experimental custom protocol, not a console
                    // connection (0), ICA (1), or the RDP wire protocol (2).
                    s.ProtocolType = 3;
                    s.fInheritAutoLogon = authenticate;
                    s.fDisableCtrlAltDel = authenticate;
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
                    s.WRdsListenerSettings.WRdsListenerSettingLevel = WRDS_LISTENER_SETTING_LEVEL_1;
                    let listener_settings = unsafe {
                        &mut s
                            .WRdsListenerSettings
                            .WRdsListenerSetting
                            .WRdsListenerSettings1
                    };
                    listener_settings.MaxProtocolListenerConnectionCount = 1;
                    listener_settings.SecurityDescriptorSize = bytes;
                    listener_settings.pSecurityDescriptor = descriptor.0.as_ptr().cast();
                    copy(&mut s.ProtocolName, "ARLab10");
                    copy(&mut s.ClientName, "AnyRemoteLab");
                    // Credentials belong to the connection callbacks. The
                    // listener settings describe policy, not an authenticated caller.
                    log_event("Lab.OnConnected.Begin", id, None, None);
                    attempted = true;
                    let connected = unsafe { callback.OnConnected(&connection, &settings.0) };
                    let callback = connected?;
                    log_event("Lab.OnConnected.Success", id, None, None);
                    let ready = unsafe { callback.OnReady() };
                    log_event(
                        "Lab.OnReady.Result",
                        id,
                        None,
                        Some(ready.as_ref().err().map(|e| e.code().0 as i64).unwrap_or(0)),
                    );
                    if ready.is_ok() {
                        let mut handles = vec![stop.0, closed.0];
                        if let Some(event) = &demo_stop {
                            handles.push(event.0);
                        }
                        let controller_index = handles.len();
                        if let Some(controller) = &lifetime {
                            handles.push(controller.0);
                        }
                        // Existing bounded probes keep their safety deadline.
                        // The explicitly opted-in controller owns session life.
                        let deadline =
                            connection_wait_limit(demo_stop.is_some(), lifetime.is_some());
                        log_event(
                            "Lab.Connection.WaitMilliseconds",
                            id,
                            None,
                            Some(deadline as i64),
                        );
                        let wait = unsafe { WaitForMultipleObjects(&handles, false, deadline) };
                        log_event("Lab.Connection.WaitResult", id, None, Some(wait.0 as i64));
                        if let Some(controller) = &lifetime {
                            let ended = controller_ended(wait, controller_index, controller)?;
                            log_event(
                                "Lab.Connection.ControllerEnded",
                                id,
                                None,
                                Some(i64::from(ended)),
                            );
                        }
                    }
                    // Every stop, closure, owner loss, or deadline ends the connection.
                    if unsafe { WaitForSingleObject(closed.0, 0) } != WAIT_OBJECT_0 {
                        let r = unsafe { callback.BrokenConnection(0, 0) };
                        log_event(
                            "Lab.BrokenConnection.Result",
                            id,
                            None,
                            Some(r.err().map(|e| e.code().0 as i64).unwrap_or(0)),
                        );
                    }
                    Ok(())
                })();
                let failed = result.is_err();
                log_event(
                    "Lab.Worker.End",
                    id,
                    None,
                    Some(result.err().map(|e| e.code().0 as i64).unwrap_or(0)),
                );
                if attempted || failed {
                    complete();
                }
            });
        drop(workers);
        if spawn.is_err() {
            unsafe {
                drop(IWRdsProtocolListenerCallback::from_raw(
                    raw_callback as *mut _,
                ));
            }
            drop(WorkerGuard(id));
            return Err(E_OUTOFMEMORY.into());
        }
        Ok(())
    })();
    if let Err(e) = result {
        log_event("Lab.Start.Error", id, None, Some(e.code().0 as i64));
        complete();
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
    credential: Option<Arc<Credentials>>,
    session_id: AtomicU32,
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
            HRes: 1280,
            VRes: 720,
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
        copy(&mut d.ProtocolName, "ARLab10");
        copy(&mut d.ClientName, "AnyRemoteLab");
        if let Some(credentials) = self.credential.as_ref() {
            d.UserName = credentials.0.UserName;
            d.Domain = credentials.0.Domain;
            d.Password = credentials.0.Password;
        }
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
        unsafe {
            p.write_bytes(0, 1);
        }
        let Some(credentials) = self.credential.as_ref() else {
            return missing();
        };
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
        log_event(
            "Connection.NotifySessionId",
            self.id,
            Some(unsafe { (*p).SessionId }),
            None,
        );
        Ok(())
    }
    fn GetInputHandles(
        &self,
        k: *mut HANDLE_PTR,
        m: *mut HANDLE_PTR,
        b: *mut HANDLE_PTR,
    ) -> Result<()> {
        // This experiment advertises no protocol input devices. It is not an
        // input implementation: test whether display/session setup may proceed
        // before adding session-scoped input, without borrowing console devices.
        self.event("Connection.GetInputHandles.Absent");
        if k.is_null() || m.is_null() || b.is_null() {
            return Err(E_POINTER.into());
        }
        for p in [k, m, b] {
            if !p.is_null() {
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
        if self.credential.is_none() || token.0 == 0 || domain.is_null() || user.is_null() {
            return Err(E_ACCESSDENIED.into());
        }
        if token_user_sid(HANDLE(token.0 as *mut _))?
            != self.credential.as_ref().ok_or(E_ACCESSDENIED)?.1
        {
            return Err(E_ACCESSDENIED.into());
        }
        // Windows authenticated this token. Restrict this VM-only prototype to
        // the one deliberately provisioned lab account.
        if !unsafe { domain.to_string()? }.eq_ignore_ascii_case("ANYREMOTE-LAB")
            || !unsafe { user.to_string()? }.eq_ignore_ascii_case("AnyRemoteLab")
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
            unsafe {
                n.write(0);
            }
        }
        missing()
    }
    fn LogonNotify(
        &self,
        _: HANDLE_PTR,
        _: &PCWSTR,
        _: &PCWSTR,
        p: *const WTS_SESSION_ID,
        _: *mut WRDS_CONNECTION_SETTINGS,
    ) -> Result<()> {
        log_event(
            "Connection.LogonNotify",
            self.id,
            if p.is_null() {
                None
            } else {
                Some(unsafe { (*p).SessionId })
            },
            None,
        );
        if !p.is_null() {
            self.session_id
                .store(unsafe { (*p).SessionId }, Ordering::Release);
        }
        unsafe {
            if let Ok(handle) = OpenEventW(
                EVENT_MODIFY_STATE,
                false,
                w!("Global\\AnyRemoteLab-RdsDemoReady-v11"),
            ) {
                let ready = Event(handle);
                SetEvent(ready.0)?;
            }
        }
        Ok(())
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
        unsafe { SetEvent(self.closed.0) }
    }
    fn GetProtocolStatus(&self, p: *mut WTS_PROTOCOL_STATUS) -> Result<()> {
        self.event("Connection.GetProtocolStatus");
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            p.write_bytes(0, 1);
        }
        Ok(())
    }
    fn GetLastInputTime(&self) -> Result<u64> {
        self.event("Connection.GetLastInputTime");
        Ok(unsafe { GetTickCount64() })
    }
    fn SetErrorInfo(&self, e: u32) -> Result<()> {
        log_event("Connection.SetErrorInfo", self.id, None, Some(e as i64));
        Ok(())
    }
    fn CreateVirtualChannel(
        &self,
        endpoint: &PCSTR,
        is_static: BOOL,
        priority: u32,
    ) -> Result<usize> {
        // Record only endpoint metadata, never channel traffic or credentials.
        let name = if endpoint.is_null() {
            "<null>".into()
        } else {
            let bytes = unsafe { endpoint.as_bytes() };
            String::from_utf8_lossy(&bytes[..bytes.len().min(128)]).into_owned()
        };
        let callback = if is_static.as_bool() {
            "Connection.CreateStaticVirtualChannel"
        } else {
            "Connection.CreateVirtualChannel"
        };
        log_event(
            &format!("{callback}.{name}"),
            self.id,
            None,
            Some(priority as i64),
        );
        if name == "WebAuthN_Channel" && !is_static.as_bool() {
            let session = self.session_id.load(Ordering::Acquire);
            let Some(credentials) = &self.credential else {
                return Err(E_ACCESSDENIED.into());
            };
            if session == u32::MAX {
                return Err(E_ACCESSDENIED.into());
            }
            let result = anyremote_virtual_channel::open_for_wts(session, &credentials.1);
            log_event(
                "Connection.WebAuthn.OpenResult",
                self.id,
                Some(session),
                Some(
                    result
                        .as_ref()
                        .err()
                        .map(|e| e.code().0 as i64)
                        .unwrap_or(0),
                ),
            );
            return result.map(|h| h.0 as usize);
        }
        missing()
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
                let allocation = unsafe { LocalAlloc(LMEM_FIXED, sid.len() * 2)? };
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
        if self.credential.is_none() || sessions.is_null() || count != 1 {
            return Err(E_ACCESSDENIED.into());
        }
        let session = unsafe { sessions.read() };
        if session <= 0 {
            return Err(E_INVALIDARG.into());
        }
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
        let supplied = unsafe { n.read() };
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
        let name: Vec<u8> = "AnyRemoteLab\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        capabilities.cbClientName = name.len() as u32;
        capabilities.rgbClientName[..name.len()].copy_from_slice(&name);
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
        self.event("Display.GetHardwareId.RemoteV11");
        if p.is_null() {
            return Err(E_POINTER.into());
        }
        let name: Vec<u16> = "AnyRemoteLab_RemoteIdd_v11\0".encode_utf16().collect();
        if n < name.len() as u32 {
            if n > 0 {
                unsafe {
                    (p.0 as *mut u16).write(0);
                }
            }
            return Err(HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0).into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(name.as_ptr(), p.0 as *mut u16, name.len());
        }
        Ok(())
    }
    fn OnDriverLoad(&self, s: u32, handle: HANDLE_PTR) -> Result<()> {
        log_event("Display.OnDriverLoad", self.id, Some(s), None);
        // This callback transfers ownership. This probe uses no driver IOCTLs.
        if handle.0 != 0 {
            unsafe {
                CloseHandle(HANDLE(handle.0 as *mut _))?;
            }
        }
        Ok(())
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
        unsafe {
            if let Ok(event) = OpenEventW(
                EVENT_MODIFY_STATE,
                false,
                w!("Global\\AnyRemoteLab-RdsDisplayReady-v11"),
            ) {
                let event = Event(event);
                SetEvent(event.0)?;
            }
        }
        Ok(())
    }
    fn OnDriverUnload(&self, s: u32) -> Result<()> {
        log_event("Display1.OnDriverUnload", self.id, Some(s), None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn controller_lifetime_uses_events_without_changing_bounded_probes() {
        assert_eq!(connection_wait_limit(false, false), 30_000);
        assert_eq!(connection_wait_limit(true, false), 3_600_000);
        assert_eq!(connection_wait_limit(true, true), INFINITE);
    }

    fn check_controller_owner_exit(abandon: bool) {
        let release = Arc::new(Event(
            unsafe { CreateEventW(None, true, false, None) }.unwrap(),
        ));
        let worker_release = release.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let mutex = Arc::new(Event(unsafe { CreateMutexW(None, true, None) }.unwrap()));
            tx.send(mutex.clone()).unwrap();
            // Only a failure bound for this test, never session pacing.
            assert_eq!(
                unsafe { WaitForSingleObject(worker_release.0, 3000) },
                WAIT_OBJECT_0
            );
            if !abandon {
                unsafe { ReleaseMutex(mutex.0) }.unwrap();
            }
        });
        let mutex = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        let stop = Event(unsafe { CreateEventW(None, true, false, None) }.unwrap());
        let handles = [stop.0, mutex.0];
        assert_eq!(
            unsafe { WaitForMultipleObjects(&handles, false, 0) },
            WAIT_TIMEOUT
        );
        unsafe { SetEvent(release.0) }.unwrap();
        let wait = unsafe { WaitForMultipleObjects(&handles, false, 3000) };
        assert_eq!(
            wait,
            WAIT_EVENT(if abandon {
                WAIT_ABANDONED.0 + 1
            } else {
                WAIT_OBJECT_0.0 + 1
            })
        );
        assert!(controller_ended(wait, 1, &mutex).unwrap());
        worker.join().unwrap();
        // The provider released the acquired lease even for abandoned owners.
        assert_eq!(unsafe { WaitForSingleObject(mutex.0, 0) }, WAIT_OBJECT_0);
        unsafe { ReleaseMutex(mutex.0) }.unwrap();
    }

    #[test]
    fn released_controller_mutex_ends_the_connection_wait() {
        check_controller_owner_exit(false);
    }

    #[test]
    fn abandoned_controller_mutex_ends_the_connection_wait() {
        check_controller_owner_exit(true);
    }

    #[test]
    fn service_readiness_and_cancellation_are_scoped_to_one_manager() {
        let ready = ServiceReady::new().unwrap();
        let next_manager = ServiceReady::new().unwrap();
        let stop = Event(unsafe { CreateEventW(None, true, false, None) }.unwrap());
        assert!(!ready.wait(&stop, 0));
        ready.update(WTS_SERVICE_START).unwrap();
        assert!(ready.wait(&stop, 0));
        assert!(!next_manager.wait(&stop, 0));
        ready.update(WTS_SERVICE_STOP).unwrap();
        assert!(!ready.wait(&stop, 0));
        ready.update(WTS_SERVICE_START).unwrap();
        unsafe { SetEvent(stop.0).unwrap() };
        assert!(!ready.wait(&stop, 0));
    }

    fn connection() -> (IWRdsProtocolConnection, Arc<Event>) {
        let closed = Arc::new(Event(
            unsafe { CreateEventW(None, true, false, None) }.unwrap(),
        ));
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        (
            Connection {
                id: 0,
                closed: closed.clone(),
                credential: None,
                session_id: AtomicU32::new(u32::MAX),
            }
            .into(),
            closed,
        )
    }
    #[test]
    fn connection_identity_and_failed_device_outputs_are_consistent() {
        let _guard = super::super::TEST_OBJECT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (c, _) = connection();
        let display: IWRdsWddmIddProps = c.cast().unwrap();
        assert_eq!(
            c.cast::<IUnknown>().unwrap(),
            display.cast::<IUnknown>().unwrap()
        );
        let (mut k, mut m, mut b) = (HANDLE_PTR(11), HANDLE_PTR(22), HANDLE_PTR(33));
        unsafe { c.GetInputHandles(&mut k, &mut m, &mut b) }.unwrap();
        assert_eq!([k.0, m.0, b.0], [0, 0, 0]);
        let mut hardware = [99u16; 8];
        assert_eq!(
            unsafe {
                (display.vtable().GetHardwareId)(display.as_raw(), PCWSTR(hardware.as_mut_ptr()), 8)
                    .ok()
            }
            .unwrap_err()
            .code(),
            HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
        );
        assert_eq!(hardware[0], 0);
    }
    #[test]
    fn close_signals_once_and_licensing_never_accepts_a_license() {
        let _guard = super::super::TEST_OBJECT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (c, event) = connection();
        assert_eq!(unsafe { WaitForSingleObject(event.0, 0) }, WAIT_TIMEOUT);
        unsafe {
            c.Close().unwrap();
            c.Close().unwrap();
        }
        assert_eq!(unsafe { WaitForSingleObject(event.0, 0) }, WAIT_OBJECT_0);
        let license = unsafe { c.GetLicenseConnection() }.unwrap();
        let mut cap = WTS_LICENSE_CAPABILITIES::default();
        let mut size = std::mem::size_of_val(&cap) as u32;
        unsafe {
            license
                .RequestLicensingCapabilities(&mut cap, &mut size)
                .unwrap();
        }
        assert_eq!(
            cap.ProtocolVer,
            WTS_LICENSE_PROTOCOL_VERSION | WTS_LICENSE_PREAMBLE_VERSION
        );
        assert_eq!(
            unsafe { license.SendClientLicense(&[]) }
                .unwrap_err()
                .code(),
            E_INVALIDARG
        );
        size = 0;
        assert_eq!(
            unsafe { license.RequestLicensingCapabilities(&mut cap, &mut size) }
                .unwrap_err()
                .code(),
            HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
        );
        assert_eq!(size, std::mem::size_of_val(&cap) as u32);
    }
    #[test]
    fn only_server_valid_client_status_is_accepted() {
        let good = [255, 3, 16, 0, 7, 0, 0, 0, 2, 0, 0, 0, 4, 0, 0, 0];
        assert!(valid_client_status(&good));
        for n in 0..16 {
            assert!(!valid_client_status(&good[..n]));
        }
        for index in [0, 2, 4, 8, 12, 14] {
            let mut bad = good;
            bad[index] ^= 1;
            assert!(!valid_client_status(&bad), "field {index}");
        }
        let mut bad = good;
        bad[1] = 2;
        assert!(!valid_client_status(&bad));
    }
    #[test]
    fn reconnect_requires_authenticated_identity_and_one_candidate() {
        let _guard = super::super::TEST_OBJECT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (unauthenticated, _) = connection();
        let arbitrator: IWRdsEnhancedFastReconnectArbitrator = unauthenticated.cast().unwrap();
        let sessions = [2, 3];
        unsafe {
            assert_eq!(
                arbitrator
                    .GetSessionForEnhancedFastReconnect(sessions.as_ptr(), 1)
                    .unwrap_err()
                    .code(),
                E_ACCESSDENIED
            );
            let mut property = [WTS_PROPERTY_VALUE::default()];
            assert_eq!(
                unauthenticated
                    .QueryProperty(
                        PROPERTY_TYPE_GET_FAST_RECONNECT_USER_SID,
                        &[],
                        &mut property
                    )
                    .unwrap_err()
                    .code(),
                E_NOTIMPL
            );
        }
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        let expected_sid = "S-1-5-21-100-200-300-1001";
        let authenticated: IWRdsProtocolConnection = Connection {
            id: 0,
            session_id: AtomicU32::new(u32::MAX),
            closed: Arc::new(Event(
                unsafe { CreateEventW(None, true, false, None) }.unwrap(),
            )),
            credential: Some(Arc::new(Credentials(
                WTS_USER_CREDENTIAL::default(),
                expected_sid.into(),
            ))),
        }
        .into();
        let arbitrator: IWRdsEnhancedFastReconnectArbitrator = authenticated.cast().unwrap();
        unsafe {
            assert_eq!(
                arbitrator
                    .GetSessionForEnhancedFastReconnect(sessions.as_ptr(), 2)
                    .unwrap_err()
                    .code(),
                E_ACCESSDENIED
            );
            assert_eq!(
                arbitrator
                    .GetSessionForEnhancedFastReconnect(std::ptr::null(), 1)
                    .unwrap_err()
                    .code(),
                E_ACCESSDENIED
            );
            assert_eq!(
                arbitrator
                    .GetSessionForEnhancedFastReconnect(sessions.as_ptr(), 1)
                    .unwrap(),
                2
            );
            let mut property = [WTS_PROPERTY_VALUE::default()];
            authenticated
                .QueryProperty(
                    PROPERTY_TYPE_GET_FAST_RECONNECT_USER_SID,
                    &[],
                    &mut property,
                )
                .unwrap();
            assert_eq!(property[0].Type, WTS_VALUE_TYPE_STRING as u16);
            let string = property[0].u.strVal;
            assert_eq!(string.pstrVal.to_string().unwrap(), expected_sid);
            assert_eq!(
                string.size as usize,
                expected_sid.encode_utf16().count() + 1
            );
            assert!(LocalFree(Some(HLOCAL(string.pstrVal.0.cast()))).is_invalid());
        }
    }
}
