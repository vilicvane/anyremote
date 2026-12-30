//! SDDL-protected full-duplex overlapped named pipe bridging Session 0's
//! `[MS-RDPEAI]` `AUDIO_INPUT` DVC responder with user-session `anyremote-windows-host`.

use crate::loopback_rdp::audin::{
    AudioInputFormat, AudioInputShared, PIPE_MSG_DEMAND_CLOSE, PIPE_MSG_DEMAND_OPEN, PIPE_MSG_PCM,
    PIPE_MSG_RESET, convert_stereo_48k_pcm,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsStr,
    mem::size_of,
    os::windows::ffi::OsStrExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
            ERROR_PIPE_CONNECTED, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL,
            INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
        },
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
            WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE,
                PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, SetNamedPipeHandleState, WaitNamedPipeW,
            },
            Threading::{
                CreateEventW, GetProcessTimes, INFINITE, OpenProcess,
                PROCESS_QUERY_LIMITED_INFORMATION, ResetEvent, SetEvent, WaitForMultipleObjects,
                WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

const MAX_AUDIO_PIPE_MESSAGE_BYTES: usize = 32 * 1024;
const CLIENT_TX_QUEUE_CAPACITY: usize = 24;

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    let mut buf: Vec<u16> = text.as_ref().encode_wide().collect();
    buf.push(0);
    buf
}

struct OwnedHandle(HANDLE);
// SAFETY: Win32 kernel pipe/event/process handles are synchronized by the OS.
unsafe impl Send for OwnedHandle {}
// SAFETY: Win32 kernel handles have no thread affinity.
unsafe impl Sync for OwnedHandle {}
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: closes owned kernel handle once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct OwnedSd(PSECURITY_DESCRIPTOR);
impl Drop for OwnedSd {
    fn drop(&mut self) {
        // SAFETY: releases security descriptor allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

impl OwnedSd {
    fn from_sddl(sddl: &str) -> Result<Self> {
        let sddl_w = wide(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: sddl_w is NUL-terminated; OwnedSd releases sd on drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_w.as_ptr()),
                1,
                &mut sd,
                None,
            )?;
        }
        Ok(Self(sd))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

fn process_created_100ns(pid: u32) -> Result<u64> {
    // SAFETY: read-only process creation-time check for kernel-authenticated pipe caller PID.
    let proc_handle =
        OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? });
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: queries creation FILETIME of owned process handle.
    unsafe {
        GetProcessTimes(
            proc_handle.0,
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )?
    };
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn read_message_overlapped(
    pipe: HANDLE,
    buf: &mut [u8],
    io_event: HANDLE,
    stop_events: &[HANDLE],
) -> Result<Option<usize>> {
    // SAFETY: resets private manual-reset overlapped event before ReadFile.
    let _ = unsafe { ResetEvent(io_event) };
    let mut ov = OVERLAPPED {
        hEvent: io_event,
        ..Default::default()
    };
    let mut read = 0u32;
    // SAFETY: buf and ov remain valid until GetOverlappedResult completes or cancels.
    let res = unsafe { ReadFile(pipe, Some(buf), Some(&mut read), Some(&mut ov)) };
    match res {
        Ok(()) => Ok(Some(read as usize)),
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
            let mut handles = Vec::with_capacity(stop_events.len() + 1);
            handles.push(io_event);
            handles.extend_from_slice(stop_events);
            // SAFETY: waits for overlapped read completion or any stop event.
            let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                let mut done = 0u32;
                // SAFETY: drains completed overlapped ReadFile result.
                match unsafe { GetOverlappedResult(pipe, &ov, &mut done, true) } {
                    Ok(()) => Ok(Some(done as usize)),
                    Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(None),
                    Err(e) => Err(e.into()),
                }
            } else {
                // SAFETY: cancels pending ReadFile before stack buffer drops.
                unsafe {
                    let _ = CancelIoEx(pipe, Some(&ov));
                    let mut done = 0u32;
                    let _ = GetOverlappedResult(pipe, &ov, &mut done, true);
                }
                Ok(None)
            }
        }
        Err(err) if err.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn write_message_overlapped(
    pipe: HANDLE,
    msg: &[u8],
    io_event: HANDLE,
    stop_events: &[HANDLE],
) -> Result<bool> {
    // SAFETY: resets private manual-reset overlapped event before WriteFile.
    let _ = unsafe { ResetEvent(io_event) };
    let mut ov = OVERLAPPED {
        hEvent: io_event,
        ..Default::default()
    };
    let mut written = 0u32;
    // SAFETY: msg and ov remain valid until GetOverlappedResult completes or cancels.
    let res = unsafe { WriteFile(pipe, Some(msg), Some(&mut written), Some(&mut ov)) };
    match res {
        Ok(()) => Ok(written as usize == msg.len()),
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
            let mut handles = Vec::with_capacity(stop_events.len() + 1);
            handles.push(io_event);
            handles.extend_from_slice(stop_events);
            // SAFETY: waits for overlapped write completion or any stop event.
            let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                let mut done = 0u32;
                // SAFETY: drains completed overlapped WriteFile result.
                match unsafe { GetOverlappedResult(pipe, &ov, &mut done, true) } {
                    Ok(()) => Ok(done as usize == msg.len()),
                    Err(_) => Ok(false),
                }
            } else {
                // SAFETY: cancels pending WriteFile before stack slice drops.
                unsafe {
                    let _ = CancelIoEx(pipe, Some(&ov));
                    let mut done = 0u32;
                    let _ = GetOverlappedResult(pipe, &ov, &mut done, true);
                }
                Ok(false)
            }
        }
        Err(_) => Ok(false),
    }
}

/// Session 0 named-pipe server for `[MS-RDPEAI]` audio input bridging.
pub(crate) struct AudioInputPipeServer {
    stop_event: Arc<OwnedHandle>,
    authorized_event: Arc<OwnedHandle>,
    allowed_host: Arc<Mutex<Option<(u32, u64)>>>,
    thread: Option<JoinHandle<()>>,
}

impl AudioInputPipeServer {
    pub(crate) fn start(
        pipe_name: String,
        user_sid: String,
        audio_shared: Arc<AudioInputShared>,
    ) -> Result<Self> {
        // SAFETY: creates private manual-reset stop/authorization events owned by AudioInputPipeServer.
        let stop_event = Arc::new(OwnedHandle(unsafe {
            CreateEventW(None, true, false, None)?
        }));
        // SAFETY: creates private manual-reset event signaled when `authorize_host` stores the child PID.
        let authorized_event = Arc::new(OwnedHandle(unsafe {
            CreateEventW(None, true, false, None)?
        }));
        let allowed_host = Arc::new(Mutex::new(None));
        let thread_stop = Arc::clone(&stop_event);
        let thread_auth_ev = Arc::clone(&authorized_event);
        let thread_allowed = Arc::clone(&allowed_host);
        let thread = thread::Builder::new()
            .name("anyremote-audin-pipe-srv".into())
            .spawn(move || {
                run_server_loop(
                    &pipe_name,
                    &user_sid,
                    audio_shared,
                    thread_stop,
                    thread_auth_ev,
                    thread_allowed,
                );
            })
            .context("spawn audio input pipe server thread")?;
        Ok(Self {
            stop_event,
            authorized_event,
            allowed_host,
            thread: Some(thread),
        })
    }

    pub(crate) fn authorize_host(&self, pid: u32, created_100ns: u64) {
        *self.allowed_host.lock().unwrap_or_else(|e| e.into_inner()) = Some((pid, created_100ns));
        // SAFETY: wakes `run_server_loop` if the host connected before `authorize_host` ran.
        let _ = unsafe { SetEvent(self.authorized_event.0) };
    }
}

impl Drop for AudioInputPipeServer {
    fn drop(&mut self) {
        // SAFETY: signals owned manual-reset stop event before joining worker.
        let _ = unsafe { SetEvent(self.stop_event.0) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_server_loop(
    pipe_name: &str,
    user_sid: &str,
    audio_shared: Arc<AudioInputShared>,
    stop_event: Arc<OwnedHandle>,
    authorized_event: Arc<OwnedHandle>,
    allowed_host: Arc<Mutex<Option<(u32, u64)>>>,
) {
    let sddl = format!("O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;{user_sid})");
    let Ok(sd) = OwnedSd::from_sddl(&sddl) else {
        return;
    };
    let pipe_w = wide(pipe_name);
    // SAFETY: private manual-reset event for ConnectNamedPipe and ReadFile.
    let Ok(io_event) = (unsafe { CreateEventW(None, true, false, None) }).map(OwnedHandle) else {
        return;
    };

    loop {
        // SAFETY: non-blocking check whether server stop was requested.
        if unsafe { WaitForSingleObject(stop_event.0, 0) } == WAIT_OBJECT_0 {
            break;
        }
        let sa = sd.attributes();
        // SAFETY: creates one overlapped message-mode duplex named pipe with explicit SDDL.
        let raw = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_w.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                MAX_AUDIO_PIPE_MESSAGE_BYTES as u32,
                MAX_AUDIO_PIPE_MESSAGE_BYTES as u32,
                0,
                Some(&sa),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        let pipe = Arc::new(OwnedHandle(raw));

        // SAFETY: resets io_event before overlapped ConnectNamedPipe.
        let _ = unsafe { ResetEvent(io_event.0) };
        let mut ov = OVERLAPPED {
            hEvent: io_event.0,
            ..Default::default()
        };
        // SAFETY: ov lives until GetOverlappedResult completes or cancels.
        let connected = match unsafe { ConnectNamedPipe(pipe.0, Some(&mut ov)) } {
            Ok(()) => true,
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                // SAFETY: waits for server stop or incoming client pipe connect.
                let wait =
                    unsafe { WaitForMultipleObjects(&[stop_event.0, io_event.0], false, INFINITE) };
                if wait.0 == WAIT_OBJECT_0.0 + 1 {
                    let mut dummy = 0u32;
                    // SAFETY: drains overlapped ConnectNamedPipe completion.
                    unsafe { GetOverlappedResult(pipe.0, &ov, &mut dummy, true) }.is_ok()
                } else {
                    // SAFETY: cancels pending ConnectNamedPipe before stack ov drops.
                    unsafe {
                        let _ = CancelIoEx(pipe.0, Some(&ov));
                        let mut dummy = 0u32;
                        let _ = GetOverlappedResult(pipe.0, &ov, &mut dummy, true);
                    }
                    break;
                }
            }
            Err(_) => false,
        };
        if !connected {
            continue;
        }

        // Verify caller PID & creation timestamp against authorized host.
        // If the newly launched host connects before `authorize_host` stores its
        // PID, wait briefly on `authorized_event` rather than dropping the pipe.
        let mut expected = *allowed_host.lock().unwrap_or_else(|e| e.into_inner());
        if expected.is_none() {
            // SAFETY: waits on owned stop and authorization events up to 5 seconds.
            let wait = unsafe {
                WaitForMultipleObjects(&[stop_event.0, authorized_event.0], false, 5_000)
            };
            if wait == WAIT_OBJECT_0 {
                break;
            }
            expected = *allowed_host.lock().unwrap_or_else(|e| e.into_inner());
        }
        let authorized = match expected {
            Some((expected_pid, expected_created)) => {
                let mut pid = 0u32;
                // SAFETY: queries kernel-authenticated client PID for connected pipe.
                unsafe { GetNamedPipeClientProcessId(pipe.0, &mut pid) }.is_ok()
                    && pid == expected_pid
                    && process_created_100ns(pid).ok() == Some(expected_created)
            }
            None => false,
        };
        if !authorized {
            continue;
        }

        // SAFETY: private manual-reset event signaling disconnect of this pipe client.
        let Ok(conn_closed) = (unsafe { CreateEventW(None, true, false, None) })
            .map(OwnedHandle)
            .map(Arc::new)
        else {
            continue;
        };

        // Spawn demand-notifier writer thread for this host connection.
        let tx_pipe = Arc::clone(&pipe);
        let tx_shared = Arc::clone(&audio_shared);
        let tx_stop = Arc::clone(&stop_event);
        let tx_closed = Arc::clone(&conn_closed);
        let tx_thread = thread::Builder::new()
            .name("anyremote-audin-pipe-tx".into())
            .spawn(move || {
                // SAFETY: private manual-reset event for overlapped WriteFile.
                let Ok(write_ev) =
                    (unsafe { CreateEventW(None, true, false, None) }).map(OwnedHandle)
                else {
                    return;
                };
                let mut last_sent: Option<Option<AudioInputFormat>> = None;
                let stops = [tx_stop.0, tx_closed.0];
                loop {
                    // SAFETY: reset demand_event before reading current_demand so concurrent
                    // transitions always re-signal it.
                    let _ = unsafe { ResetEvent(tx_shared.demand_event_handle()) };
                    let current = tx_shared.current_demand();
                    if last_sent != Some(current) {
                        let ok = match current {
                            Some(fmt) => {
                                let msg = fmt.encode_pipe_open();
                                write_message_overlapped(tx_pipe.0, &msg, write_ev.0, &stops)
                                    .unwrap_or(false)
                            }
                            None => write_message_overlapped(
                                tx_pipe.0,
                                &[PIPE_MSG_DEMAND_CLOSE],
                                write_ev.0,
                                &stops,
                            )
                            .unwrap_or(false),
                        };
                        if !ok {
                            break;
                        }
                        last_sent = Some(current);
                    }
                    let wait_handles = [tx_stop.0, tx_closed.0, tx_shared.demand_event_handle()];
                    // SAFETY: event-driven wait on stop, connection close, or demand transition.
                    let wait = unsafe { WaitForMultipleObjects(&wait_handles, false, INFINITE) };
                    if wait.0 != WAIT_OBJECT_0.0 + 2 {
                        break;
                    }
                }
            })
            .ok();

        // Read PCM chunks / reset commands from host until pipe disconnects or server stops.
        let mut buf = vec![0u8; MAX_AUDIO_PIPE_MESSAGE_BYTES];
        let read_stops = [stop_event.0];
        loop {
            match read_message_overlapped(pipe.0, &mut buf, io_event.0, &read_stops) {
                Ok(Some(n)) if n > 0 => match buf[0] {
                    PIPE_MSG_PCM if n > 1 => audio_shared.push_pcm(&buf[1..n]),
                    PIPE_MSG_RESET => audio_shared.reset_pcm(),
                    _ => {}
                },
                _ => break,
            }
        }

        // SAFETY: notify demand-writer thread that this host pipe closed.
        let _ = unsafe { SetEvent(conn_closed.0) };
        if let Some(t) = tx_thread {
            let _ = t.join();
        }
        audio_shared.reset_pcm();
    }
}

/// User-session host client connected to Session 0's `AudioInputPipeServer`.
pub(crate) struct AudioInputPipeClient {
    format: Arc<Mutex<Option<AudioInputFormat>>>,
    tx: Mutex<Option<mpsc::SyncSender<Vec<u8>>>>,
    stop_flag: Arc<AtomicBool>,
    stop_event: Arc<OwnedHandle>,
    rx_thread: Option<JoinHandle<()>>,
    tx_thread: Option<JoinHandle<()>>,
}

impl AudioInputPipeClient {
    pub(crate) fn connect(
        pipe_name: &str,
        on_demand: impl Fn(Option<AudioInputFormat>) + Send + Sync + 'static,
    ) -> Result<Self> {
        let pipe_w = wide(pipe_name);
        let mut raw = INVALID_HANDLE_VALUE;
        for attempt in 0..4 {
            // SAFETY: opens run-scoped Session 0 audio-input named pipe with FILE_FLAG_OVERLAPPED.
            match unsafe {
                CreateFileW(
                    PCWSTR(pipe_w.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    Default::default(),
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            } {
                Ok(h) => {
                    raw = h;
                    break;
                }
                Err(err) if attempt < 3 && err.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    // SAFETY: bounded wait for Session 0 pipe instance to become available.
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(pipe_w.as_ptr()), 250) };
                }
                Err(err) => return Err(err).context("open Session 0 audio-input named pipe"),
            }
        }
        ensure!(
            raw != INVALID_HANDLE_VALUE,
            "invalid audio-input pipe handle"
        );
        let pipe = Arc::new(OwnedHandle(raw));

        let mode = PIPE_READMODE_MESSAGE;
        // SAFETY: switches owned message pipe client handle into message read mode.
        unsafe { SetNamedPipeHandleState(pipe.0, Some(&mode), None, None) }
            .context("set audio-input pipe message mode")?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        // SAFETY: creates private manual-reset stop event owned by AudioInputPipeClient.
        let stop_event = Arc::new(OwnedHandle(unsafe {
            CreateEventW(None, true, false, None)?
        }));
        let format = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(CLIENT_TX_QUEUE_CAPACITY);

        let rx_pipe = Arc::clone(&pipe);
        let rx_format = Arc::clone(&format);
        let rx_stop = Arc::clone(&stop_event);
        let rx_stop_flag = Arc::clone(&stop_flag);
        let rx_thread = thread::Builder::new()
            .name("anyremote-audin-client-rx".into())
            .spawn(move || {
                // SAFETY: private manual-reset event for overlapped ReadFile.
                let Ok(read_ev) =
                    (unsafe { CreateEventW(None, true, false, None) }).map(OwnedHandle)
                else {
                    return;
                };
                let mut buf = [0u8; 64];
                let stops = [rx_stop.0];
                while !rx_stop_flag.load(Ordering::Acquire) {
                    match read_message_overlapped(rx_pipe.0, &mut buf, read_ev.0, &stops) {
                        Ok(Some(n)) if n > 0 => match buf[0] {
                            PIPE_MSG_DEMAND_OPEN => {
                                if let Some(fmt) = AudioInputFormat::decode_pipe_open(&buf[..n]) {
                                    *rx_format.lock().unwrap_or_else(|e| e.into_inner()) =
                                        Some(fmt);
                                    on_demand(Some(fmt));
                                }
                            }
                            PIPE_MSG_DEMAND_CLOSE => {
                                *rx_format.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                on_demand(None);
                            }
                            _ => {}
                        },
                        _ => break,
                    }
                }
                *rx_format.lock().unwrap_or_else(|e| e.into_inner()) = None;
                on_demand(None);
            })
            .context("spawn audio-input client reader thread")?;

        let tx_pipe = Arc::clone(&pipe);
        let tx_stop = Arc::clone(&stop_event);
        let tx_thread = thread::Builder::new()
            .name("anyremote-audin-client-tx".into())
            .spawn(move || {
                // SAFETY: private manual-reset event for overlapped WriteFile.
                let Ok(write_ev) =
                    (unsafe { CreateEventW(None, true, false, None) }).map(OwnedHandle)
                else {
                    return;
                };
                let stops = [tx_stop.0];
                while let Ok(msg) = rx.recv() {
                    if !write_message_overlapped(tx_pipe.0, &msg, write_ev.0, &stops)
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            })
            .context("spawn audio-input client writer thread")?;

        Ok(Self {
            format,
            tx: Mutex::new(Some(tx)),
            stop_flag,
            stop_event,
            rx_thread: Some(rx_thread),
            tx_thread: Some(tx_thread),
        })
    }

    /// Converts 48 kHz stereo i16 LE PCM to the active `AUDIO_INPUT` format
    /// and forwards it to Session 0 without blocking.
    pub(crate) fn send_pcm_48k_stereo(&self, pcm_48k_stereo: &[u8]) {
        let Some(target) = *self.format.lock().unwrap_or_else(|e| e.into_inner()) else {
            return;
        };
        let converted = convert_stereo_48k_pcm(pcm_48k_stereo, target);
        if converted.is_empty() || 1 + converted.len() > MAX_AUDIO_PIPE_MESSAGE_BYTES {
            return;
        }
        let mut msg = Vec::with_capacity(1 + converted.len());
        msg.push(PIPE_MSG_PCM);
        msg.extend_from_slice(&converted);
        if let Some(tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.try_send(msg);
        }
    }

    pub(crate) fn reset(&self) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.try_send(vec![PIPE_MSG_RESET]);
        }
    }
}

impl Drop for AudioInputPipeClient {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        *self.tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
        // SAFETY: signals owned manual-reset stop event so both pipe threads exit promptly.
        let _ = unsafe { SetEvent(self.stop_event.0) };
        if let Some(t) = self.tx_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.rx_thread.take() {
            let _ = t.join();
        }
    }
}
