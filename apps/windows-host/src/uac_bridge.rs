//! Supervised `LocalSystem` bridge for temporary Windows UAC secure desktop
//! (`WinSta0\Winlogon`) viewing and pointer/keyboard control.
//!
//! Security invariants:
//! - `AnyRemoteServer` (`LocalSystem`) accepts requests on `SERVICE_UAC_PIPE`
//!   only from the exact `anyremote-windows-host.exe` instance it currently
//!   supervises, and only while WTS confirms the target user session is
//!   `Active` and `Unlocked`.
//! - The spawned `--uac-helper` runs on `WinSta0\Winlogon` in that exact
//!   session, verifies `LocalSystem`, `WinSta0\Winlogon`, active input desktop
//!   `"Winlogon"`, unlocked WTS state, live host handle, and a visible
//!   `%SystemRoot%\System32\consent.exe` window before capturing any frame or
//!   injecting any `SendInput` event. Lock screens and Ctrl+Alt+Del SAS screens
//!   without `consent.exe` never produce frames or accept input.

use crate::native;
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{
    Button,
    uac::{ClientEvent, MAX_EVENT_PACKET_BYTES, MAX_FRAME_PACKET_BYTES, ServerFrame, Stream},
};
use anyremote_windows_session::{ConnectionState, LockState, Session};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    io::Write,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_PIPE_CONNECTED, FILETIME, GetLastError, HANDLE, HLOCAL, HMODULE,
            HWND, INVALID_HANDLE_VALUE, LPARAM, LocalFree, RECT, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::DXGI_FORMAT_B8G8R8A8_UNORM, CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST,
                DXGI_ERROR_INVALID_CALL, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
                DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1,
                IDXGIOutputDuplication,
            },
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC,
                CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC,
                GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
                MonitorFromWindow, ReleaseDC, SRCCOPY, SelectObject,
            },
        },
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
            DuplicateTokenEx, GetTokenInformation, IsWellKnownSid, PSECURITY_DESCRIPTOR,
            SECURITY_ATTRIBUTES, SecurityImpersonation, SetTokenInformation, TOKEN_ACCESS_MASK,
            TOKEN_QUERY, TOKEN_USER, TokenPrimary, TokenSessionId, TokenUser, WinLocalSystemSid,
        },
        Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
                PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
            },
            RemoteDesktop::ProcessIdToSessionId,
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation,
                GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_NAME,
            },
            SystemInformation::GetSystemDirectoryW,
            SystemServices::MAXIMUM_ALLOWED,
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
                GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetProcessTimes,
                OpenProcess, OpenProcessToken, PROCESS_INFORMATION, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
                STARTUPINFOW, TerminateProcess, WaitForSingleObject,
            },
        },
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
                KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
                MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
                VIRTUAL_KEY,
            },
            WindowsAndMessaging::{
                EnumWindows, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId,
                IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
                SM_YVIRTUALSCREEN,
            },
        },
    },
    core::{BOOL, Interface, PCWSTR, PWSTR},
};

pub(crate) const SERVICE_UAC_PIPE: &str = r"\\.\pipe\AnyRemote.Server.Uac";
const HELPER_MAX_LIFETIME: Duration = Duration::from_secs(180);
const CONSENT_WAIT_BUDGET: Duration = Duration::from_millis(4_500);
const CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Clone, Debug)]
pub(crate) enum SupervisedHost {
    Direct {
        pid: u32,
        created_100ns: u64,
        session_id: u32,
        user_sid: String,
    },
    Exclusive {
        run_dir: PathBuf,
    },
}

#[derive(Serialize, Deserialize)]
struct ServiceReply {
    pipe: Option<String>,
    error: Option<String>,
}

struct SendableHandle(OwnedHandle);
// SAFETY: Win32 process/pipe kernel handles have no thread affinity and synchronize in the kernel.
unsafe impl Send for SendableHandle {}

pub(crate) struct ServiceUacSupervisor {
    scope: Arc<Mutex<Option<SupervisedHost>>>,
}

impl ServiceUacSupervisor {
    pub(crate) fn start(staged_host_exe: PathBuf) -> Result<Self> {
        let scope: Arc<Mutex<Option<SupervisedHost>>> = Arc::new(Mutex::new(None));
        let worker_scope = Arc::clone(&scope);
        std::thread::Builder::new()
            .name("anyremote-svc-uac".into())
            .spawn(move || run_service_pipe_loop(&staged_host_exe, worker_scope))
            .context("spawn service UAC pipe supervisor")?;
        Ok(Self { scope })
    }

    pub(crate) fn set_scope(&self, next: Option<SupervisedHost>) {
        *self.scope.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }
}

fn run_service_pipe_loop(staged_host_exe: &Path, scope: Arc<Mutex<Option<SupervisedHost>>>) {
    // Allow interactive/authenticated callers to open the pipe handle; actual
    // authorization verifies the exact supervised host process kernel object.
    let sddl = "O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";
    let mut active_helper: Option<(SendableHandle, SendableHandle, Instant)> = None;

    loop {
        if let Some((helper, _job, started)) = &active_helper {
            let raw = HANDLE(helper.0.as_raw_handle());
            // SAFETY: non-blocking liveness query on owned helper process handle.
            let done = unsafe { WaitForSingleObject(raw, 0) } == WAIT_OBJECT_0;
            if done {
                active_helper = None;
            } else if started.elapsed() >= HELPER_MAX_LIFETIME {
                // SAFETY: bounded lifetime enforcement on our own spawned helper.
                let _ = unsafe { TerminateProcess(raw, 1) };
                active_helper = None;
            }
        }

        let Ok(pipe) = create_sddl_pipe(SERVICE_UAC_PIPE, sddl, true) else {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        let raw_pipe = HANDLE(pipe.as_raw_handle());
        // SAFETY: synchronous server wait on newly created named pipe handle.
        let connected = match unsafe { ConnectNamedPipe(raw_pipe, None) } {
            Ok(()) => true,
            Err(_) => {
                // SAFETY: inspect last Win32 error immediately after ConnectNamedPipe.
                unsafe { GetLastError() == ERROR_PIPE_CONNECTED }
            }
        };
        if !connected {
            continue;
        }

        let reply =
            match authorize_and_spawn_helper(raw_pipe, staged_host_exe, &scope, &mut active_helper)
            {
                Ok(worker_pipe) => ServiceReply {
                    pipe: Some(worker_pipe),
                    error: None,
                },
                Err(error) => ServiceReply {
                    pipe: None,
                    error: Some(error.to_string()),
                },
            };

        if let Ok(bytes) = serde_json::to_vec(&reply) {
            let _ = write_sync_packet(raw_pipe, &bytes);
        }
        // Drop `pipe` (`CloseHandle`) without calling `DisconnectNamedPipe`:
        // `CloseHandle` transitions this single-use instance to `FILE_PIPE_CLOSING_STATE`
        // so the supervised host finishes reading the buffered reply cleanly, whereas
        // `DisconnectNamedPipe` purges unread bytes (`ERROR_PIPE_NOT_CONNECTED`).
    }
}

fn authorize_and_spawn_helper(
    pipe: HANDLE,
    staged_host_exe: &Path,
    scope: &Arc<Mutex<Option<SupervisedHost>>>,
    active_helper: &mut Option<(SendableHandle, SendableHandle, Instant)>,
) -> Result<String> {
    let mut client_pid = 0u32;
    // SAFETY: query kernel-authenticated PID of the connected named-pipe client.
    unsafe { GetNamedPipeClientProcessId(pipe, &mut client_pid) }
        .context("query UAC pipe client PID")?;
    ensure!(client_pid != 0, "invalid UAC pipe client PID");

    // SAFETY: retain the exact client process lifetime throughout verification.
    let client_proc = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            client_pid,
        )
    }
    .context("open UAC pipe client process")?;
    // SAFETY: OpenProcess transferred one owned handle.
    let client_owned = unsafe { OwnedHandle::from_raw_handle(client_proc.0) };
    let client_raw = HANDLE(client_owned.as_raw_handle());

    let current_scope = scope
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .context("no supervised host active")?;

    let (session_id, user_sid) = match current_scope {
        SupervisedHost::Direct {
            pid,
            created_100ns,
            session_id,
            user_sid,
        } => {
            ensure!(
                client_pid == pid && process_created_100ns(client_raw)? == created_100ns,
                "UAC request did not come from supervised DirectDesktop host"
            );
            (session_id, user_sid)
        }
        SupervisedHost::Exclusive { run_dir } => {
            let expected_exe = run_dir.join("anyremote-windows-host.exe");
            let actual_exe = process_image_win32(client_raw)?;
            ensure!(
                actual_exe.eq_ignore_ascii_case(&expected_exe.to_string_lossy()),
                "UAC request did not come from supervised ExclusiveVirtual host"
            );
            let agent_bytes = std::fs::read(run_dir.join("agent.json"))
                .context("read supervised ExclusiveVirtual agent.json")?;
            let agent_val: serde_json::Value = serde_json::from_slice(&agent_bytes)?;
            let sid = agent_val
                .pointer("/session/session_id")
                .and_then(serde_json::Value::as_u64)
                .context("missing session_id in agent.json")? as u32;
            let usid = agent_val
                .pointer("/session/user_sid")
                .and_then(serde_json::Value::as_str)
                .context("missing user_sid in agent.json")?
                .to_owned();
            let mut actual_sid = 0u32;
            // SAFETY: read-only session query for retained client PID.
            unsafe { ProcessIdToSessionId(client_pid, &mut actual_sid)? };
            ensure!(actual_sid == sid, "host session mismatch");
            (sid, usid)
        }
    };

    ensure!(session_id > 0, "invalid target session 0");
    let session = Session::open(session_id).context("open target WTS session")?;
    let live = session.read().context("read target WTS session")?;
    ensure!(
        session.identity().user_sid.eq_ignore_ascii_case(&user_sid),
        "target WTS session user SID changed"
    );
    ensure!(
        live.state == ConnectionState::Active && live.lock == LockState::Unlocked,
        "refusing secure-desktop helper while session is inactive or locked"
    );

    if let Some((old, _job, _)) = active_helper.take() {
        let raw = HANDLE(old.0.as_raw_handle());
        // SAFETY: retire any prior helper before spawning a fresh one.
        unsafe {
            if WaitForSingleObject(raw, 0) == WAIT_TIMEOUT {
                let _ = TerminateProcess(raw, 1);
                let _ = WaitForSingleObject(raw, 500);
            }
        }
    }

    let nonce = random_hex_nonce()?;
    let worker_pipe = format!(r"\\.\pipe\AnyRemote.UacWorker.{session_id}.{nonce}");
    let (helper, job) = spawn_winlogon_helper(
        staged_host_exe,
        session_id,
        client_pid,
        &user_sid,
        &worker_pipe,
    )?;
    *active_helper = Some((SendableHandle(helper), SendableHandle(job), Instant::now()));
    Ok(worker_pipe)
}

fn spawn_winlogon_helper(
    staged_host_exe: &Path,
    session_id: u32,
    host_pid: u32,
    user_sid: &str,
    worker_pipe: &str,
) -> Result<(OwnedHandle, OwnedHandle)> {
    ensure!(
        staged_host_exe.is_absolute() && staged_host_exe.is_file(),
        "missing staged host executable for UAC helper"
    );
    let mut sys_token = HANDLE::default();
    // SAFETY: open LocalSystem service process primary token.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            &mut sys_token,
        )?
    };
    // SAFETY: OpenProcessToken returned one owned handle.
    let sys_token = unsafe { OwnedHandle::from_raw_handle(sys_token.0) };

    let mut dup_token = HANDLE::default();
    // SAFETY: duplicate LocalSystem primary token so we can assign target SessionId.
    unsafe {
        DuplicateTokenEx(
            HANDLE(sys_token.as_raw_handle()),
            TOKEN_ACCESS_MASK(MAXIMUM_ALLOWED),
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut dup_token,
        )?
    };
    // SAFETY: DuplicateTokenEx returned one owned handle.
    let dup_token = unsafe { OwnedHandle::from_raw_handle(dup_token.0) };

    // SAFETY: set target interactive session ID on the duplicated LocalSystem token.
    unsafe {
        SetTokenInformation(
            HANDLE(dup_token.as_raw_handle()),
            TokenSessionId,
            (&raw const session_id).cast(),
            size_of::<u32>() as u32,
        )?
    };

    let exe_w = wide(staged_host_exe.as_os_str())?;
    let cwd = staged_host_exe
        .parent()
        .context("staged host executable has no parent")?;
    let cwd_w = wide(cwd.as_os_str())?;
    let cmd_str = format!(
        "\"{}\" --uac-helper --session-id {} --host-pid {} --user-sid \"{}\" --pipe \"{}\"",
        staged_host_exe.display(),
        session_id,
        host_pid,
        user_sid,
        worker_pipe
    );
    let mut cmd_w = wide(OsStr::new(&cmd_str))?;
    let mut desktop_w = wide(OsStr::new(r"winsta0\winlogon"))?;
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
        ..Default::default()
    };
    // SAFETY: create kill-on-close job so service shutdown always reaps --uac-helper.
    let job_raw = unsafe { CreateJobObjectW(None, None) }.context("create UAC helper job")?;
    // SAFETY: transfer newly created job handle to RAII owner.
    let job = unsafe { OwnedHandle::from_raw_handle(job_raw.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: configure kill-on-close limit on owned job object.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .context("configure UAC helper job")?;
    }

    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: all UTF-16 buffers outlive synchronous CreateProcessAsUserW; no handles inherited.
    unsafe {
        CreateProcessAsUserW(
            Some(HANDLE(dup_token.as_raw_handle())),
            PCWSTR(exe_w.as_ptr()),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            None,
            PCWSTR(cwd_w.as_ptr()),
            &startup,
            &mut pi,
        )
    }
    .context("spawn WinSta0\\Winlogon UAC helper")?;
    // SAFETY: close primary thread handle immediately; bind process to kill-on-close job.
    let proc_owned = unsafe {
        let _ = CloseHandle(pi.hThread);
        OwnedHandle::from_raw_handle(pi.hProcess.0)
    };
    // SAFETY: assign newly spawned helper to service-owned kill-on-close job.
    if let Err(error) = unsafe {
        AssignProcessToJobObject(
            HANDLE(job.as_raw_handle()),
            HANDLE(proc_owned.as_raw_handle()),
        )
    } {
        // SAFETY: terminate helper if job assignment failed.
        unsafe {
            let _ = TerminateProcess(HANDLE(proc_owned.as_raw_handle()), 1);
        }
        return Err(error).context("assign UAC helper to job");
    }
    Ok((proc_owned, job))
}

/// Entry point for `anyremote-windows-host.exe --uac-helper`.
pub(crate) fn run_uac_helper(
    session_id: u32,
    host_pid: u32,
    user_sid: String,
    pipe_name: String,
) -> Result<()> {
    let _dpi = native::PhysicalPixels::new()?;
    ensure!(
        session_id > 0 && host_pid != 0,
        "invalid UAC helper arguments"
    );
    ensure!(
        user_sid.starts_with("S-1-5-"),
        "invalid UAC helper user SID"
    );
    ensure!(is_local_system()?, "UAC helper must run as LocalSystem");

    let mut actual_session = 0u32;
    // SAFETY: read-only session query for current process.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut actual_session)? };
    ensure!(actual_session == session_id, "UAC helper session mismatch");

    // SAFETY: borrowed station and thread desktop handles for name verification.
    let (station, thread_desk) = unsafe {
        (
            GetProcessWindowStation()?,
            GetThreadDesktop(GetCurrentThreadId())?,
        )
    };
    ensure!(
        user_object_name(HANDLE(station.0))?.eq_ignore_ascii_case("WinSta0")
            && user_object_name(HANDLE(thread_desk.0))?.eq_ignore_ascii_case("Winlogon"),
        "UAC helper is not attached to WinSta0\\Winlogon"
    );

    // SAFETY: retain host process handle to detect host exit.
    let host_raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            host_pid,
        )
    }
    .context("open supervised host from UAC helper")?;
    // SAFETY: OpenProcess transferred one owned handle.
    let host_owned = unsafe { OwnedHandle::from_raw_handle(host_raw.0) };
    let host_handle = HANDLE(host_owned.as_raw_handle());

    let sddl = format!("O:SYG:SYD:P(A;;GA;;;SY)(A;;GRGW;;;{user_sid})");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let mut ledger = HeldInputLedger::default();
    let expected_consent = consent_exe_path()?;
    let run_res = rt.block_on(async {
        let server_pipe = create_async_sddl_pipe(&pipe_name, &sddl)?;
        tokio::time::timeout(Duration::from_secs(5), server_pipe.connect())
            .await
            .context("timed out waiting for host on UAC worker pipe")?
            .context("connect UAC worker pipe")?;

        let raw_pipe = HANDLE(server_pipe.as_raw_handle());
        let mut client_pid = 0u32;
        // SAFETY: verify the connected client PID is the exact supervised host PID.
        unsafe { GetNamedPipeClientProcessId(raw_pipe, &mut client_pid)? };
        ensure!(
            client_pid == host_pid,
            "unexpected client on UAC worker pipe"
        );

        let wait_start = Instant::now();
        let consent_hwnd = loop {
            match verify_active_uac(session_id, host_handle, &expected_consent) {
                Ok(Some(hwnd)) => break hwnd,
                Ok(None) if wait_start.elapsed() < CONSENT_WAIT_BUDGET => {
                    tokio::time::sleep(Duration::from_millis(35)).await;
                }
                _ => return Ok(()),
            }
        };

        helper_stream_loop(
            server_pipe,
            session_id,
            host_handle,
            &expected_consent,
            consent_hwnd,
            &mut ledger,
        )
        .await
    });
    if verify_active_uac(session_id, host_handle, &expected_consent)
        .ok()
        .flatten()
        .is_some()
    {
        ledger.release_all();
    }
    run_res
}

async fn helper_stream_loop(
    server_pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    session_id: u32,
    host_handle: HANDLE,
    expected_consent: &str,
    initial_consent: HWND,
    ledger: &mut HeldInputLedger,
) -> Result<()> {
    let (mut pipe_read, mut pipe_write) = tokio::io::split(server_pipe);
    let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<ClientEvent>(64);
    let reader_task = tokio::spawn(async move {
        while let Ok(Some(bytes)) = read_async_packet(&mut pipe_read, MAX_EVENT_PACKET_BYTES).await
        {
            if let Ok(ev) = ClientEvent::decode(&bytes) {
                if in_tx.send(ev).await.is_err() {
                    break;
                }
            } else {
                break;
            }
        }
    });

    let mut capturer: Option<WinlogonCapturer> = None;
    let mut prev_bgra: Vec<u8> = Vec::new();
    let mut prev_bounds = [0i32; 4];
    let mut sent_initial = false;
    let started = Instant::now();

    loop {
        if started.elapsed() >= HELPER_MAX_LIFETIME {
            break;
        }
        let Some(consent_hwnd) = (match verify_active_uac(session_id, host_handle, expected_consent)
        {
            Ok(v) => v,
            Err(_) => break,
        }) else {
            if sent_initial {
                // consent.exe closed after user clicked Yes/No or pressed Esc.
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            continue;
        };

        let target_hwnd = if !consent_hwnd.0.is_null() {
            consent_hwnd
        } else {
            initial_consent
        };
        let bounds = monitor_bounds_for_window(target_hwnd)?;
        while let Ok(ev) = in_rx.try_recv() {
            if verify_active_uac(session_id, host_handle, expected_consent)
                .ok()
                .flatten()
                .is_some()
            {
                apply_uac_input(&ev, bounds, ledger);
            } else {
                reader_task.abort();
                return Ok(());
            }
        }
        if capturer.as_ref().is_none_or(|c| c.bounds != bounds) {
            capturer = Some(WinlogonCapturer::new(bounds)?);
            prev_bgra.clear();
        }

        let cap = capturer.as_mut().expect("capturer initialized");
        if let Some(pixels) = cap.capture(!sent_initial) {
            // Re-verify Winlogon remained active across capture before publishing pixels.
            if verify_active_uac(session_id, host_handle, expected_consent).is_err() {
                break;
            }
            let force_keyframe =
                !sent_initial || prev_bounds != bounds || prev_bgra.len() != pixels.len();
            if force_keyframe {
                if is_nonuniform_bgra(pixels) {
                    let frame = ServerFrame::from_raw_bgra(
                        bounds,
                        [0, 0, bounds[2] as u32, bounds[3] as u32],
                        true,
                        pixels,
                    )?;
                    let encoded = frame.encode()?;
                    if write_async_packet(&mut pipe_write, &encoded).await.is_err() {
                        break;
                    }
                    prev_bgra.clear();
                    prev_bgra.extend_from_slice(pixels);
                    prev_bounds = bounds;
                    sent_initial = true;
                }
            } else if let Some((dirty, cropped)) =
                compute_dirty_rect(&prev_bgra, pixels, bounds[2] as u32, bounds[3] as u32)
            {
                let is_full = dirty == [0, 0, bounds[2] as u32, bounds[3] as u32];
                let frame = ServerFrame::from_raw_bgra(bounds, dirty, is_full, &cropped)?;
                let encoded = frame.encode()?;
                if write_async_packet(&mut pipe_write, &encoded).await.is_err() {
                    break;
                }
                prev_bgra.copy_from_slice(pixels);
            }
        }

        tokio::select! {
            maybe_ev = in_rx.recv() => {
                let Some(first_ev) = maybe_ev else { break; };
                if verify_active_uac(session_id, host_handle, expected_consent)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    apply_uac_input(&first_ev, prev_bounds, ledger);
                } else {
                    break;
                }
                while let Ok(ev) = in_rx.try_recv() {
                    if verify_active_uac(session_id, host_handle, expected_consent)
                        .ok()
                        .flatten()
                        .is_some()
                    {
                        apply_uac_input(&ev, prev_bounds, ledger);
                    } else {
                        reader_task.abort();
                        return Ok(());
                    }
                }
                // Short settle so XAML button hover / expand-details paints before next BitBlt.
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
            _ = tokio::time::sleep(CAPTURE_POLL_INTERVAL) => {}
        }
    }
    reader_task.abort();
    Ok(())
}

/// Host-side task running inside `anyremote-windows-host.exe` (`network::serve`).
pub(crate) async fn run_host_bridge(
    mut target_rx: tokio::sync::watch::Receiver<Option<u64>>,
    live_connections: Arc<
        Mutex<std::collections::HashMap<u64, anyremote_session::passkey::Connection>>,
    >,
) {
    loop {
        let target_conn = *target_rx.borrow_and_update();
        let Some(conn_id) = target_conn else {
            if target_rx.changed().await.is_err() {
                break;
            }
            continue;
        };

        let quic_conn = live_connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&conn_id)
            .cloned();
        let Some(quic_conn) = quic_conn else {
            tokio::select! {
                res = target_rx.changed() => {
                    if res.is_err() { break; }
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            continue;
        };

        if let Err(error) = bridge_single_uac_session(conn_id, quic_conn, &mut target_rx).await {
            crate::diagnostic!("uac host bridge error (connection={conn_id}): {error:#}");
        }

        // If target_rx still names the same connection (e.g. non-UAC desktop or
        // helper exited after UAC closed before DefaultActive hint settled), wait
        // briefly or until target_rx changes so we never spin in a tight loop.
        if *target_rx.borrow() == Some(conn_id) {
            tokio::select! {
                res = target_rx.changed() => {
                    if res.is_err() { break; }
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    }
}

async fn bridge_single_uac_session(
    conn_id: u64,
    quic_conn: anyremote_session::passkey::Connection,
    target_rx: &mut tokio::sync::watch::Receiver<Option<u64>>,
) -> Result<()> {
    let worker_pipe_name = request_worker_pipe_from_service().await?;
    let mut worker_pipe = connect_async_pipe(&worker_pipe_name).await?;

    // Wait for the first real consent.exe keyframe before opening ARUC to the client.
    let first_bytes = tokio::select! {
        _ = target_rx.changed() => {
            if *target_rx.borrow() != Some(conn_id) {
                return Ok(());
            }
            match read_async_packet(&mut worker_pipe, MAX_FRAME_PACKET_BYTES).await? {
                Some(b) => b,
                None => bail!("UAC worker pipe closed without initial frame"),
            }
        }
        res = read_async_packet(&mut worker_pipe, MAX_FRAME_PACKET_BYTES) => {
            match res? {
                Some(b) => b,
                None => bail!("UAC worker pipe closed without initial frame"),
            }
        }
    };
    if *target_rx.borrow() != Some(conn_id) {
        return Ok(());
    }
    let first_frame = ServerFrame::decode(&first_bytes)?;
    let mut quic_stream = Stream::open(&quic_conn).await?;
    quic_stream.write_frame(&first_frame).await?;
    crate::diagnostic!(
        "uac host bridge: streaming UAC desktop to connection {conn_id} ({}x{})",
        first_frame.monitor_bounds[2],
        first_frame.monitor_bounds[3]
    );

    let (mut pipe_read, mut pipe_write) = tokio::io::split(worker_pipe);
    loop {
        tokio::select! {
            changed = target_rx.changed() => {
                if changed.is_err() || *target_rx.borrow() != Some(conn_id) {
                    break;
                }
            }
            frame_res = read_async_packet(&mut pipe_read, MAX_FRAME_PACKET_BYTES) => {
                match frame_res? {
                    Some(bytes) => {
                        let frame = ServerFrame::decode(&bytes)?;
                        quic_stream.write_frame(&frame).await?;
                    }
                    None => break,
                }
            }
            ev_res = quic_stream.read_event() => {
                match ev_res? {
                    Some(ev) => {
                        let bytes = ev.encode()?;
                        write_async_packet(&mut pipe_write, &bytes).await?;
                    }
                    None => break,
                }
            }
        }
    }
    let _ = quic_stream.finish();
    Ok(())
}

async fn request_worker_pipe_from_service() -> Result<String> {
    let mut svc_pipe = connect_async_pipe(SERVICE_UAC_PIPE).await?;
    let bytes = read_async_packet(&mut svc_pipe, 4096)
        .await?
        .context("service UAC pipe closed without reply")?;
    let reply: ServiceReply = serde_json::from_slice(&bytes)?;
    if let Some(err) = reply.error {
        bail!("service UAC supervisor refused helper: {err}");
    }
    reply.pipe.context("service UAC reply missing worker pipe")
}

async fn connect_async_pipe(
    name: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match ClientOptions::new().open(name) {
            Ok(client) => return Ok(client),
            Err(err)
                if err.raw_os_error() == Some(231) && tokio::time::Instant::now() < deadline =>
            {
                // ERROR_PIPE_BUSY (231)
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => return Err(err).with_context(|| format!("open pipe {name}")),
        }
    }
}

async fn read_async_packet<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let mut first = [0u8; 1];
    match reader.read(&mut first).await {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(err)
            if err.kind() == std::io::ErrorKind::BrokenPipe || err.raw_os_error() == Some(233) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err.into()),
    }
    let mut prefix = [first[0], 0, 0, 0];
    reader
        .read_exact(&mut prefix[1..])
        .await
        .context("read async pipe packet header")?;
    let len = u32::from_le_bytes(prefix) as usize;
    ensure!(
        len > 0 && len <= max_bytes,
        "invalid pipe packet size {len}"
    );
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .context("read async pipe packet body")?;
    Ok(Some(buf))
}

async fn write_async_packet<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
) -> Result<()> {
    let len = (bytes.len() as u32).to_le_bytes();
    writer.write_all(&len).await?;
    writer.write_all(bytes).await?;
    writer.flush().await?;
    Ok(())
}

fn write_sync_packet(pipe: HANDLE, payload: &[u8]) -> Result<()> {
    let mut packet = Vec::with_capacity(4 + payload.len());
    packet.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    packet.extend_from_slice(payload);

    // SAFETY: borrow the caller's live pipe handle solely for synchronous write; forget prevents close.
    let mut file = unsafe { std::fs::File::from_raw_handle(pipe.0) };
    let res = file.write_all(&packet);
    std::mem::forget(file);
    res.context("write UAC pipe packet")
}

struct WinlogonCapturer {
    bounds: [i32; 4],
    dxgi: Option<DxgiMonitorCapturer>,
    gdi: Option<GdiMonitorCapturer>,
}

impl WinlogonCapturer {
    fn new(bounds: [i32; 4]) -> Result<Self> {
        let dxgi = DxgiMonitorCapturer::new(bounds).ok();
        let gdi = GdiMonitorCapturer::new(bounds[2], bounds[3]).ok();
        ensure!(
            dxgi.is_some() || gdi.is_some(),
            "neither DXGI nor GDI monitor capture could initialize on Winlogon"
        );
        Ok(Self { bounds, dxgi, gdi })
    }

    fn capture(&mut self, waiting_for_initial: bool) -> Option<&[u8]> {
        enum Poll {
            Ready,
            Empty,
            Fallback,
            Failed,
        }
        let poll = match self.dxgi.as_mut() {
            Some(dxgi) => {
                let timeout_ms = if waiting_for_initial { 120 } else { 15 };
                match dxgi.capture(timeout_ms) {
                    Ok(Some(pixels)) if !waiting_for_initial || is_nonuniform_bgra(pixels) => {
                        Poll::Ready
                    }
                    Ok(_) if !waiting_for_initial => Poll::Empty,
                    Ok(_) => Poll::Fallback,
                    Err(_) => Poll::Failed,
                }
            }
            None => Poll::Fallback,
        };
        match poll {
            Poll::Ready => return Some(&self.dxgi.as_ref().expect("dxgi ready").buffer),
            Poll::Empty => return None,
            Poll::Failed => self.dxgi = None,
            Poll::Fallback => {}
        }
        if let Some(gdi) = self.gdi.as_mut()
            && let Ok(pixels) = gdi.capture(self.bounds[0], self.bounds[1])
            && (!waiting_for_initial || is_nonuniform_bgra(pixels))
        {
            return Some(pixels);
        }
        None
    }
}

struct DxgiMonitorCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    buffer: Vec<u8>,
    width: u32,
    height: u32,
}

impl DxgiMonitorCapturer {
    fn new(bounds: [i32; 4]) -> Result<Self> {
        let [left, top, width, height] = bounds;
        ensure!(width > 0 && height > 0, "invalid DXGI monitor bounds");
        let right = left + width;
        let bottom = top + height;

        // SAFETY: create DXGI 1.1 factory on caller's WinSta0\Winlogon desktop.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
        let mut fallback = None;
        let mut matched = None;

        let mut adapter_idx = 0u32;
        'outer: loop {
            // SAFETY: enumerate DXGI adapters sequentially until DXGI_ERROR_NOT_FOUND.
            let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.into()),
            };
            let mut output_idx = 0u32;
            loop {
                // SAFETY: enumerate outputs on this DXGI adapter.
                let output = match unsafe { adapter.EnumOutputs(output_idx) } {
                    Ok(o) => o,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => break,
                };
                // SAFETY: query output desktop coordinates and attachment status.
                if let Ok(desc) = unsafe { output.GetDesc() }
                    && desc.AttachedToDesktop.as_bool()
                {
                    let rc = desc.DesktopCoordinates;
                    let w = rc.right - rc.left;
                    let h = rc.bottom - rc.top;
                    if w == width && h == height {
                        if rc.left == left
                            && rc.top == top
                            && rc.right == right
                            && rc.bottom == bottom
                        {
                            matched = Some((adapter.clone(), output));
                            break 'outer;
                        }
                        if fallback.is_none() {
                            fallback = Some((adapter.clone(), output));
                        }
                    }
                }
                output_idx += 1;
            }
            adapter_idx += 1;
        }

        let (adapter, output) = matched
            .or(fallback)
            .context("no matching attached DXGI output on Winlogon")?;
        let base_adapter: IDXGIAdapter = adapter.cast()?;
        let output1: IDXGIOutput1 = output.cast()?;
        let mut device = None;
        let mut context = None;
        // SAFETY: create D3D11 device on the selected output's adapter.
        unsafe {
            D3D11CreateDevice(
                Some(&base_adapter),
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = device.context("D3D11CreateDevice returned no device")?;
        let context = context.context("D3D11CreateDevice returned no context")?;
        // SAFETY: LocalSystem on WinSta0\Winlogon is authorized for DuplicateOutput.
        let duplication = unsafe { output1.DuplicateOutput(&device) }?;
        let total = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .context("DXGI buffer overflow")?;

        Ok(Self {
            device,
            context,
            output: output1,
            duplication: Some(duplication),
            staging: None,
            buffer: vec![0u8; total],
            width: width as u32,
            height: height as u32,
        })
    }

    fn capture(&mut self, timeout_ms: u32) -> Result<Option<&[u8]>> {
        if self.duplication.is_none() {
            // SAFETY: reacquire output duplication after transient access loss.
            self.duplication = Some(unsafe { self.output.DuplicateOutput(&self.device) }?);
        }
        let dup = self.duplication.as_ref().expect("duplication present");
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let (info, resource, _release) = loop {
            let rem_ms = if timeout_ms == 0 {
                0
            } else {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(u128::from(timeout_ms)) as u32
            };
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            // SAFETY: bounded wait for next composited Winlogon frame.
            match unsafe { dup.AcquireNextFrame(rem_ms, &mut info, &mut resource) } {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e)
                    if e.code() == DXGI_ERROR_ACCESS_LOST
                        || e.code() == DXGI_ERROR_INVALID_CALL =>
                {
                    self.duplication = None;
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            }

            struct FrameRelease<'a>(&'a IDXGIOutputDuplication);
            impl Drop for FrameRelease<'_> {
                fn drop(&mut self) {
                    // SAFETY: balance successful AcquireNextFrame before next acquire or drop.
                    unsafe {
                        let _ = self.0.ReleaseFrame();
                    }
                }
            }
            let release = FrameRelease(dup);
            if info.LastPresentTime > 0 && info.AccumulatedFrames > 0 {
                break (info, resource, release);
            }
            drop(resource);
            drop(release);
            if timeout_ms == 0 || Instant::now() >= deadline {
                return Ok(None);
            }
        };
        let _ = info;
        let Some(resource) = resource else {
            return Ok(None);
        };
        let texture: ID3D11Texture2D = resource.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: inspect acquired desktop texture dimensions and format.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width != self.width
            || desc.Height != self.height
            || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        {
            return Ok(None);
        }

        let need_staging = self.staging.as_ref().is_none_or(|st| {
            let mut st_desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: inspect cached staging texture dimensions.
            unsafe { st.GetDesc(&mut st_desc) };
            st_desc.Width != desc.Width || st_desc.Height != desc.Height
        });
        if need_staging {
            let mut st_desc = desc;
            st_desc.Usage = D3D11_USAGE_STAGING;
            st_desc.BindFlags = 0;
            st_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            st_desc.MiscFlags = 0;
            let mut created = None;
            // SAFETY: allocate reusable CPU-readable staging texture matching output size.
            unsafe {
                self.device
                    .CreateTexture2D(&st_desc, None, Some(&mut created))?;
            }
            self.staging = created;
        }
        let staging = self.staging.as_ref().context("missing staging texture")?;
        // SAFETY: copy GPU desktop texture into CPU staging texture and map for read.
        unsafe {
            self.context.CopyResource(staging, &texture);
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: map staging subresource 0 for synchronous CPU readback.
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        struct UnmapGuard<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
        impl Drop for UnmapGuard<'_> {
            fn drop(&mut self) {
                // SAFETY: balance Map on staging subresource 0.
                unsafe {
                    self.0.Unmap(self.1, 0);
                }
            }
        }
        let _unmap = UnmapGuard(&self.context, staging);
        if mapped.pData.is_null() {
            return Ok(None);
        }
        let row_bytes = (self.width as usize) * 4;
        let pitch = mapped.RowPitch as usize;
        if pitch < row_bytes {
            return Ok(None);
        }
        for y in 0..(self.height as usize) {
            // SAFETY: mapped.pData has at least height * RowPitch readable bytes until _unmap drops.
            unsafe {
                let src = mapped.pData.cast::<u8>().add(y * pitch);
                let dst = self.buffer.as_mut_ptr().add(y * row_bytes);
                ptr::copy_nonoverlapping(src, dst, row_bytes);
            }
        }
        Ok(Some(&self.buffer))
    }
}

struct GdiMonitorCapturer {
    screen_dc: HDC,
    memory_dc: HDC,
    bitmap: HBITMAP,
    previous_obj: HGDIOBJ,
    bits: *mut u8,
    len: usize,
    width: i32,
    height: i32,
}

impl GdiMonitorCapturer {
    fn new(width: i32, height: i32) -> Result<Self> {
        ensure!(width > 0 && height > 0, "invalid monitor dimensions");
        let len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .context("monitor BGRA size overflow")?;
        // SAFETY: acquire screen DC on current WinSta0\Winlogon desktop.
        let screen_dc = unsafe { GetDC(None) };
        ensure!(!screen_dc.0.is_null(), "GetDC(NULL) failed on Winlogon");
        // SAFETY: create compatible memory DC for BitBlt.
        let memory_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if memory_dc.0.is_null() {
            // SAFETY: release screen DC on early failure.
            unsafe {
                let _ = ReleaseDC(None, screen_dc);
            }
            bail!("CreateCompatibleDC failed");
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = ptr::null_mut();
        // SAFETY: allocate top-down 32-bpp BGRA DIB section.
        let bitmap = match unsafe {
            CreateDIBSection(Some(screen_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        } {
            Ok(bmp) if !bits.is_null() => bmp,
            res => {
                // SAFETY: clean up DCs on DIB allocation failure.
                unsafe {
                    let _ = DeleteDC(memory_dc);
                    let _ = ReleaseDC(None, screen_dc);
                }
                return Err(match res {
                    Err(error) => anyhow::Error::from(error).context("CreateDIBSection failed"),
                    Ok(_) => anyhow::anyhow!("CreateDIBSection returned null buffer"),
                });
            }
        };
        // SAFETY: select DIB section into memory_dc for lifetime of capturer.
        let previous_obj = unsafe { SelectObject(memory_dc, HGDIOBJ(bitmap.0)) };
        Ok(Self {
            screen_dc,
            memory_dc,
            bitmap,
            previous_obj,
            bits: bits.cast::<u8>(),
            len,
            width,
            height,
        })
    }

    fn capture(&mut self, left: i32, top: i32) -> Result<&[u8]> {
        // SAFETY: BitBlt into our selected DIB section, followed by GdiFlush before CPU read.
        unsafe {
            BitBlt(
                self.memory_dc,
                0,
                0,
                self.width,
                self.height,
                Some(self.screen_dc),
                left,
                top,
                SRCCOPY | CAPTUREBLT,
            )
            .context("BitBlt Winlogon monitor")?;
            let _ = GdiFlush();
            Ok(std::slice::from_raw_parts(self.bits, self.len))
        }
    }
}

impl Drop for GdiMonitorCapturer {
    fn drop(&mut self) {
        // SAFETY: restore original GDI object and release owned bitmap and DCs once.
        unsafe {
            let _ = SelectObject(self.memory_dc, self.previous_obj);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.memory_dc);
            let _ = ReleaseDC(None, self.screen_dc);
        }
    }
}

fn is_nonuniform_bgra(bgra: &[u8]) -> bool {
    if bgra.len() < 8 {
        return false;
    }
    let first = &bgra[..3];
    bgra.as_chunks::<64>()
        .0
        .iter()
        .any(|chunk| &chunk[..3] != first)
}

fn compute_dirty_rect(
    prev: &[u8],
    curr: &[u8],
    width: u32,
    height: u32,
) -> Option<([u32; 4], Vec<u8>)> {
    let stride = (width as usize) * 4;
    let mut min_y = height;
    let mut max_y = 0u32;
    let mut min_x = width;
    let mut max_x = 0u32;

    for y in 0..height {
        let row_start = (y as usize) * stride;
        let p_row = &prev[row_start..row_start + stride];
        let c_row = &curr[row_start..row_start + stride];
        if p_row == c_row {
            continue;
        }
        min_y = min_y.min(y);
        max_y = y;
        let p_pixels = p_row.as_chunks::<4>().0;
        let c_pixels = c_row.as_chunks::<4>().0;
        let first_diff = p_pixels
            .iter()
            .zip(c_pixels)
            .position(|(a, b)| a[..3] != b[..3]);
        if let Some(x0) = first_diff {
            let x1 = p_pixels
                .iter()
                .zip(c_pixels)
                .rposition(|(a, b)| a[..3] != b[..3])
                .unwrap_or(x0);
            min_x = min_x.min(x0 as u32);
            max_x = max_x.max(x1 as u32);
        }
    }

    if min_x > max_x || min_y > max_y {
        return None;
    }

    let dw = max_x - min_x + 1;
    let dh = max_y - min_y + 1;
    let mut cropped = Vec::with_capacity((dw as usize) * (dh as usize) * 4);
    for y in min_y..=max_y {
        let start = (y as usize) * stride + (min_x as usize) * 4;
        let end = start + (dw as usize) * 4;
        cropped.extend_from_slice(&curr[start..end]);
    }
    Some(([min_x, min_y, dw, dh], cropped))
}

#[derive(Default)]
struct HeldInputLedger {
    left: bool,
    right: bool,
    middle: bool,
    x1: bool,
    x2: bool,
    keys: Vec<(u16, u16, bool)>,
}

impl HeldInputLedger {
    fn release_all(&mut self) {
        let mut inputs = Vec::new();
        for (held, flag, data) in [
            (&mut self.left, MOUSEEVENTF_LEFTUP, 0u32),
            (&mut self.right, MOUSEEVENTF_RIGHTUP, 0u32),
            (&mut self.middle, MOUSEEVENTF_MIDDLEUP, 0u32),
            (&mut self.x1, MOUSEEVENTF_XUP, 1u32),
            (&mut self.x2, MOUSEEVENTF_XUP, 2u32),
        ] {
            if *held {
                *held = false;
                inputs.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            mouseData: data,
                            dwFlags: flag,
                            ..Default::default()
                        },
                    },
                });
            }
        }
        for (vk, sc, ext) in self.keys.drain(..) {
            inputs.push(make_key_input(vk, sc, ext, false));
        }
        if !inputs.is_empty() {
            // SAFETY: release only previously injected held buttons/keys on Winlogon.
            let _ = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        }
    }
}

fn apply_uac_input(event: &ClientEvent, monitor_bounds: [i32; 4], ledger: &mut HeldInputLedger) {
    match *event {
        ClientEvent::ReleaseAll => ledger.release_all(),
        ClientEvent::PointerMove { x, y } => {
            if let Some((dx, dy)) = normalize_point(x, y, monitor_bounds) {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                            ..Default::default()
                        },
                    },
                };
                // SAFETY: verified Winlogon consent desktop immediately before this call.
                let _ = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
            }
        }
        ClientEvent::PointerButton { x, y, button, down } => {
            let Some((dx, dy)) = normalize_point(x, y, monitor_bounds) else {
                return;
            };
            let (flag, data, slot): (MOUSE_EVENT_FLAGS, u32, &mut bool) = match (button, down) {
                (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0, &mut ledger.left),
                (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0, &mut ledger.left),
                (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0, &mut ledger.right),
                (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0, &mut ledger.right),
                (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0, &mut ledger.middle),
                (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0, &mut ledger.middle),
                (Button::X1, true) => (MOUSEEVENTF_XDOWN, 1, &mut ledger.x1),
                (Button::X1, false) => (MOUSEEVENTF_XUP, 1, &mut ledger.x1),
                (Button::X2, true) => (MOUSEEVENTF_XDOWN, 2, &mut ledger.x2),
                (Button::X2, false) => (MOUSEEVENTF_XUP, 2, &mut ledger.x2),
            };
            *slot = down;
            let inputs = [
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                            ..Default::default()
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            mouseData: data,
                            dwFlags: flag,
                            ..Default::default()
                        },
                    },
                },
            ];
            // SAFETY: verified Winlogon consent desktop immediately before this call.
            let _ = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        }
        ClientEvent::PointerWheel {
            x,
            y,
            delta,
            horizontal,
        } => {
            let Some((dx, dy)) = normalize_point(x, y, monitor_bounds) else {
                return;
            };
            let flag = if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            };
            let inputs = [
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                            ..Default::default()
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            mouseData: (delta as i32) as u32,
                            dwFlags: flag,
                            ..Default::default()
                        },
                    },
                },
            ];
            // SAFETY: verified Winlogon consent desktop immediately before this call.
            let _ = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        }
        ClientEvent::Key {
            virtual_key,
            scan_code,
            extended,
            down,
        } => {
            // Never forward Ctrl+Alt+Del SAS or Windows lock key combinations.
            if matches!(virtual_key, 0x5B | 0x5C) {
                return;
            }
            if down {
                if !ledger.keys.iter().any(|&(vk, _, _)| vk == virtual_key)
                    && ledger.keys.len() < 32
                {
                    ledger.keys.push((virtual_key, scan_code, extended));
                }
            } else {
                ledger.keys.retain(|&(vk, _, _)| vk != virtual_key);
            }
            let input = make_key_input(virtual_key, scan_code, extended, down);
            // SAFETY: verified Winlogon consent desktop immediately before this call.
            let _ = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
        }
    }
}

fn make_key_input(vk: u16, scan_code: u16, extended: bool, down: bool) -> INPUT {
    let mut flags = if down {
        Default::default()
    } else {
        KEYEVENTF_KEYUP
    };
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if scan_code != 0 {
        flags |= KEYEVENTF_SCANCODE;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan_code,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn normalize_point(x: i32, y: i32, [ml, mt, mw, mh]: [i32; 4]) -> Option<(i32, i32)> {
    if mw <= 0 || mh <= 0 {
        return None;
    }
    let cx = x.clamp(ml, ml + mw - 1);
    let cy = y.clamp(mt, mt + mh - 1);
    // SAFETY: read-only physical virtual-screen dimensions on PerMonitorAwareV2 thread.
    let (vl, vt, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if vw <= 1 || vh <= 1 {
        return None;
    }
    let px = i64::from(cx) - i64::from(vl);
    let py = i64::from(cy) - i64::from(vt);
    if px < 0 || px >= i64::from(vw) || py < 0 || py >= i64::from(vh) {
        return None;
    }
    let dx = ((px * 65535 + i64::from(vw - 1) / 2) / i64::from(vw - 1)) as i32;
    let dy = ((py * 65535 + i64::from(vh - 1) / 2) / i64::from(vh - 1)) as i32;
    Some((dx, dy))
}

fn monitor_bounds_for_window(hwnd: HWND) -> Result<[i32; 4]> {
    // SAFETY: query monitor containing the verified consent window (or primary monitor).
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info.cbSize is initialized for GetMonitorInfoW.
    let monitor_ok = unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool();
    ensure!(monitor_ok, "GetMonitorInfoW failed on Winlogon");
    let r = info.rcMonitor;
    ensure!(
        r.right > r.left && r.bottom > r.top,
        "empty Winlogon monitor bounds"
    );
    Ok([r.left, r.top, r.right - r.left, r.bottom - r.top])
}

fn verify_active_uac(
    session_id: u32,
    host_handle: HANDLE,
    expected_consent_exe: &str,
) -> Result<Option<HWND>> {
    // SAFETY: non-blocking liveness check on retained host handle.
    let host_alive = unsafe { WaitForSingleObject(host_handle, 0) } == WAIT_TIMEOUT;
    ensure!(host_alive, "supervised host exited");
    // SAFETY: open current input desktop with read-only metadata permission.
    let desk = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
        .context("open active input desktop")?;
    struct DeskGuard(HDESK);
    impl Drop for DeskGuard {
        fn drop(&mut self) {
            // SAFETY: close uniquely owned desktop handle.
            unsafe {
                let _ = CloseDesktop(self.0);
            }
        }
    }
    let _desk = DeskGuard(desk);
    let name = user_object_name(HANDLE(desk.0))?;
    ensure!(
        name.eq_ignore_ascii_case("Winlogon"),
        "active input desktop is no longer Winlogon ({name})"
    );

    let snap = anyremote_windows_session::query(session_id).context("query WTS session")?;
    ensure!(
        snap.state == ConnectionState::Active && snap.lock == LockState::Unlocked,
        "session is no longer active and unlocked"
    );

    Ok(find_visible_consent_window(
        session_id,
        expected_consent_exe,
    ))
}

fn find_visible_consent_window(session_id: u32, expected_consent_exe: &str) -> Option<HWND> {
    struct Search<'a> {
        session_id: u32,
        expected: &'a str,
        found: Option<HWND>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam borrows stack-allocated Search through synchronous EnumWindows.
        let search = unsafe { &mut *(lparam.0 as *mut Search<'_>) };
        // SAFETY: read-only visibility and bounds check on Winlogon HWND.
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut rect = RECT::default();
        // SAFETY: query window rectangle into stack storage.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err()
            || rect.right - rect.left < 64
            || rect.bottom - rect.top < 64
        {
            return BOOL(1);
        }
        let mut pid = 0u32;
        // SAFETY: read-only PID query for top-level HWND.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 {
            return BOOL(1);
        }
        let mut proc_sid = 0u32;
        // SAFETY: read-only session query for owning PID.
        if unsafe { ProcessIdToSessionId(pid, &mut proc_sid) }.is_err()
            || proc_sid != search.session_id
        {
            return BOOL(1);
        }
        // SAFETY: open query-limited handle to verify exact consent.exe path.
        if let Ok(proc) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            // SAFETY: wrap owned handle so it closes at scope end.
            let owned = unsafe { OwnedHandle::from_raw_handle(proc.0) };
            if let Ok(img) = process_image_win32(HANDLE(owned.as_raw_handle()))
                && img.eq_ignore_ascii_case(search.expected)
            {
                search.found = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut search = Search {
        session_id,
        expected: expected_consent_exe,
        found: None,
    };
    // SAFETY: synchronous top-level window enumeration on current thread desktop.
    let _ = unsafe { EnumWindows(Some(callback), LPARAM((&raw mut search) as isize)) };
    search.found
}

fn create_async_sddl_pipe(
    name: &str,
    sddl: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let sddl_w = wide(OsStr::new(sddl))?;
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: sddl_w is NUL-terminated; sd freed by LocalFree guard below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            1,
            &mut sd,
            None,
        )?
    };
    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            // SAFETY: sd was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
    let _guard = SdGuard(sd);
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: sa points to a valid SECURITY_ATTRIBUTES with SDDL descriptor alive across this call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .in_buffer_size(64 * 1024)
            .out_buffer_size(256 * 1024)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut sa).cast())
    }
    .with_context(|| format!("create overlapped UAC worker pipe {name}"))
}

fn create_sddl_pipe(name: &str, sddl: &str, multi_instance: bool) -> Result<OwnedHandle> {
    let sddl_w = wide(OsStr::new(sddl))?;
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: sddl_w is NUL-terminated; sd freed by LocalFree guard below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            1,
            &mut sd,
            None,
        )?
    };
    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            // SAFETY: sd was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.0)));
            }
        }
    }
    let _guard = SdGuard(sd);
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let name_w = wide(OsStr::new(name))?;
    let max_instances = if multi_instance {
        PIPE_UNLIMITED_INSTANCES
    } else {
        1
    };
    // SAFETY: create local-only duplex byte pipe protected by explicit SDDL DACL.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name_w.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(PIPE_ACCESS_DUPLEX.0),
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            max_instances,
            256 * 1024,
            64 * 1024,
            1000,
            Some(&sa),
        )
    };
    ensure!(
        handle != INVALID_HANDLE_VALUE && !handle.is_invalid(),
        "CreateNamedPipeW({name}) failed: {}",
        windows::core::Error::from_thread()
    );
    // SAFETY: valid owned pipe handle returned by CreateNamedPipeW.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn consent_exe_path() -> Result<String> {
    let mut buf = vec![0u16; 4096];
    // SAFETY: read system directory into bounded UTF-16 buffer.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    ensure!(len > 0 && len < buf.len(), "GetSystemDirectoryW failed");
    Ok(format!(
        "{}\\consent.exe",
        String::from_utf16_lossy(&buf[..len])
    ))
}

fn process_image_win32(process: HANDLE) -> Result<String> {
    let mut buf = vec![0u16; 4096];
    let mut len = buf.len() as u32;
    // SAFETY: query Win32 image path on retained process handle.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )?
    };
    Ok(String::from_utf16_lossy(&buf[..len as usize]))
}

fn process_created_100ns(process: HANDLE) -> Result<u64> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: query creation timestamp on retained process handle.
    unsafe {
        GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user)?;
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn user_object_name(object: HANDLE) -> Result<String> {
    let mut buf = [0u16; 512];
    let mut needed = 0u32;
    // SAFETY: read-only user object name query into stack storage.
    unsafe {
        GetUserObjectInformationW(
            object,
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            Some(&mut needed),
        )?
    };
    ensure!(
        needed >= 2 && (needed as usize) <= size_of_val(&buf),
        "invalid object name"
    );
    let units = (needed as usize / 2).saturating_sub(1);
    Ok(String::from_utf16_lossy(&buf[..units]))
}

fn is_local_system() -> Result<bool> {
    let mut token = HANDLE::default();
    // SAFETY: open current process token for query.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)? };
    // SAFETY: wrap owned token handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let mut bytes = 0u32;
    // SAFETY: size probe for TokenUser.
    unsafe {
        let _ = GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            None,
            0,
            &mut bytes,
        );
    }
    ensure!(bytes as usize >= size_of::<TOKEN_USER>(), "short TokenUser");
    let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: aligned storage sized from TokenUser probe.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )?;
        let user = &*storage.as_ptr().cast::<TOKEN_USER>();
        Ok(IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool())
    }
}

fn random_hex_nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: fill stack array from Windows system CSPRNG.
    unsafe {
        BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()?;
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn wide(value: &OsStr) -> Result<Vec<u16>> {
    let mut v: Vec<u16> = value.encode_wide().collect();
    ensure!(!v.contains(&0), "embedded NUL in Win32 string");
    v.push(0);
    Ok(v)
}
