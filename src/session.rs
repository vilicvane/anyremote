//! Read-only session, desktop and token diagnostics for capture/input experiments.
//!
//! An inaccessible input desktop is an observation, not proof of a locked session:
//! a secure UAC desktop or a desktop ACL can produce the same access-denied result.

use std::{
    fs::File,
    io::{BufWriter, Write},
    mem::size_of,
    path::Path,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsValidSid,
            TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
            TokenElevation, TokenElevationType, TokenIntegrityLevel, TokenUIAccess,
        },
        System::{
            RemoteDesktop::{
                ProcessIdToSessionId, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
                WTSClientProtocolType, WTSConnectState, WTSFreeMemory,
                WTSGetActiveConsoleSessionId, WTSINFOEXW, WTSQuerySessionInformationW,
                WTSSessionInfoEx,
            },
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetThreadDesktop,
                GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_NAME,
            },
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, OpenProcessToken,
            },
        },
    },
    core::{Error, PWSTR},
};

/// No timestamp is included here so callers can compare snapshots for changes.
pub fn snapshot() -> Value {
    // All native calls only query state; owned handles are closed in their helper.
    unsafe {
        let pid = GetCurrentProcessId();
        let tid = GetCurrentThreadId();
        let os = os_version();
        let mut session_id = 0;
        let process_session = match ProcessIdToSessionId(pid, &mut session_id) {
            Ok(()) => json!({
                "id": session_id,
                "connection": connection_snapshot(session_id),
                "lock": lock_snapshot(session_id, &os),
            }),
            Err(error) => json!({ "error": windows_error(&error) }),
        };
        let console_id = WTSGetActiveConsoleSessionId();

        let input_desktop =
            match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
                Ok(desktop) => {
                    let value = json!({ "opened": true, "name": desktop_name(desktop) });
                    let _ = CloseDesktop(desktop);
                    value
                }
                Err(error) => json!({ "opened": false, "error": windows_error(&error) }),
            };
        let thread_desktop = match GetThreadDesktop(tid) {
            // This handle belongs to the thread and must not be closed here.
            Ok(desktop) => json!({ "name": desktop_name(desktop) }),
            Err(error) => json!({ "error": windows_error(&error) }),
        };

        json!({
            "process_id": pid,
            "thread_id": tid,
            "process_session": process_session,
            "active_console_session_id": if console_id == u32::MAX { None } else { Some(console_id) },
            "input_desktop": input_desktop,
            "thread_desktop": thread_desktop,
            "process_token": token_snapshot(),
            "os": os,
        })
    }
}

/// Poll every 100 ms, writing a start record, changed snapshots, and an end record.
/// Each record is flushed so manual lock/UAC tests preserve evidence as it arrives.
/// The output is newly created rather than truncating a previous experiment.
pub fn observe(seconds: u64, output: &Path) -> Result<()> {
    let file = File::options()
        .write(true)
        .create_new(true)
        .open(output)
        .with_context(|| format!("create session observation {}", output.display()))?;
    let mut writer = BufWriter::new(file);
    let start = Instant::now();
    let duration = Duration::from_secs(seconds);
    let mut last = snapshot();
    let mut samples = 1_u64;
    let mut changes = 0_u64;
    write_record(
        &mut writer,
        "start",
        start,
        json!({
            "poll_interval_ms": 100,
            "requested_seconds": seconds,
            "snapshot": last,
        }),
    )?;

    while start.elapsed() < duration {
        let remaining = duration.saturating_sub(start.elapsed());
        thread::sleep(Duration::from_millis(100).min(remaining));
        let current = snapshot();
        samples += 1;
        if current != last {
            changes += 1;
            write_record(&mut writer, "change", start, json!({ "snapshot": current }))?;
            last = current;
        }
    }

    write_record(
        &mut writer,
        "end",
        start,
        json!({
            "sample_count": samples,
            "change_count": changes,
            "snapshot": last,
        }),
    )
}

fn write_record(
    writer: &mut impl Write,
    event: &str,
    start: Instant,
    details: Value,
) -> Result<()> {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    serde_json::to_writer(
        &mut *writer,
        &json!({
            "event": event,
            "unix_time_ms": timestamp_ms,
            "elapsed_ms": start.elapsed().as_millis(),
            "details": details,
        }),
    )?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn windows_error(error: &Error) -> Value {
    let code = error.code().0 as u32;
    let win32_code = if code & 0xffff_0000 == 0x8007_0000 {
        Some(code & 0xffff)
    } else {
        None
    };
    json!({
        "hresult": format!("0x{code:08X}"),
        "win32_code": win32_code,
        "message": error.to_string(),
    })
}

fn desktop_name(desktop: HDESK) -> Value {
    unsafe {
        let mut needed = 0;
        let probe =
            GetUserObjectInformationW(HANDLE(desktop.0), UOI_NAME, None, 0, Some(&mut needed));
        if needed == 0 {
            return match probe {
                Err(error) => json!({ "error": windows_error(&error) }),
                Ok(()) => json!({ "error": "desktop name has zero length" }),
            };
        }
        let mut buffer = vec![0_u16; (needed as usize).div_ceil(size_of::<u16>())];
        match GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            (buffer.len() * size_of::<u16>()) as u32,
            Some(&mut needed),
        ) {
            Ok(()) => {
                let end = buffer
                    .iter()
                    .position(|&value| value == 0)
                    .unwrap_or(buffer.len());
                json!(String::from_utf16_lossy(&buffer[..end]))
            }
            Err(error) => json!({ "error": windows_error(&error) }),
        }
    }
}

fn connection_snapshot(session_id: u32) -> Value {
    // WTSClientProtocolType is a USHORT. WTSConnectState is a 32-bit enum.
    json!({
        "protocol": query_session_number(session_id, WTSClientProtocolType, 2, |value| match value {
            0 => "console",
            1 => "legacy",
            2 => "rdp",
            _ => "unknown",
        }),
        "state": query_session_number(session_id, WTSConnectState, 4, |value| match value {
            0 => "active",
            1 => "connected",
            2 => "connect_query",
            3 => "shadow",
            4 => "disconnected",
            5 => "idle",
            6 => "listen",
            7 => "reset",
            8 => "down",
            9 => "init",
            _ => "unknown",
        }),
    })
}

fn lock_snapshot(session_id: u32, os: &Value) -> Value {
    // Query the session's own lock flag, independently of whether the input
    // desktop can be opened. In particular, UAC access denial is not a lock flag.
    // SessionFlags has reversed meanings on Windows 7 / Server 2008 R2:
    // https://learn.microsoft.com/windows/win32/api/wtsapi32/ns-wtsapi32-wtsinfoex_level1_w
    let reversed = match (os["major"].as_u64(), os["minor"].as_u64()) {
        (Some(6), Some(1)) => Some(true),
        (Some(6), Some(minor)) if minor >= 2 => Some(false),
        (Some(major), Some(_)) if major >= 10 => Some(false),
        _ => None,
    };
    let mut result = json!({
        "source": "WTSSessionInfoEx.SessionFlags",
        "value": null,
        "name": "unknown",
        "locked": null,
        "mapping": match reversed {
            Some(true) => "windows_7_server_2008_r2_reversed",
            Some(false) => "documented",
            None => "unknown_os_version",
        },
    });
    unsafe {
        let mut buffer = PWSTR::null();
        let mut bytes = 0;
        match WTSQuerySessionInformationW(
            None,
            session_id,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        ) {
            Err(error) => result["error"] = windows_error(&error),
            Ok(()) => {
                result["bytes"] = json!(bytes);
                if buffer.is_null() || (bytes as usize) < size_of::<u32>() {
                    result["error"] = json!("WTS returned no extended session header");
                } else {
                    let level = buffer.0.cast::<u32>().read_unaligned();
                    result["level"] = json!(level);
                    if level != 1 {
                        result["error"] = json!("unsupported WTS extended session level");
                    } else if (bytes as usize) < size_of::<WTSINFOEXW>() {
                        result["error"] =
                            json!("WTS returned an undersized extended session buffer");
                    } else {
                        let info = buffer.0.cast::<WTSINFOEXW>().read_unaligned();
                        let details = info.Data.WTSInfoExLevel1;
                        let flags = details.SessionFlags as u32;
                        result["session_id"] = json!(details.SessionId);
                        result["connection_state_value"] = json!(details.SessionState.0);
                        // Keep both representations of the LONG: UNKNOWN is
                        // signed -1, documented as the bit pattern 0xFFFFFFFF.
                        result["value"] = json!(flags);
                        result["signed_value"] = json!(details.SessionFlags);
                        if details.SessionId != session_id {
                            result["error"] = json!("WTS returned a different session ID");
                        } else {
                            let locked = match (flags, reversed) {
                                (WTS_SESSIONSTATE_LOCK, Some(reverse)) => Some(!reverse),
                                (WTS_SESSIONSTATE_UNLOCK, Some(reverse)) => Some(reverse),
                                _ => None,
                            };
                            result["locked"] = json!(locked);
                            result["name"] = json!(match locked {
                                Some(true) => "locked",
                                Some(false) => "unlocked",
                                None => "unknown",
                            });
                        }
                    }
                }
            }
        }
        if !buffer.is_null() {
            WTSFreeMemory(buffer.0.cast());
        }
    }
    result
}

fn query_session_number(
    session_id: u32,
    class: windows::Win32::System::RemoteDesktop::WTS_INFO_CLASS,
    expected_bytes: u32,
    label: fn(u32) -> &'static str,
) -> Value {
    unsafe {
        let mut buffer = PWSTR::null();
        let mut bytes = 0;
        if let Err(error) =
            WTSQuerySessionInformationW(None, session_id, class, &mut buffer, &mut bytes)
        {
            return json!({ "error": windows_error(&error) });
        }
        let value = if buffer.is_null() || bytes < expected_bytes {
            json!({ "error": "WTS returned an undersized buffer", "bytes": bytes })
        } else {
            let number = if expected_bytes == 2 {
                buffer.0.read_unaligned() as u32
            } else {
                buffer.0.cast::<u32>().read_unaligned()
            };
            json!({ "value": number, "name": label(number) })
        };
        if !buffer.is_null() {
            WTSFreeMemory(buffer.0.cast());
        }
        value
    }
}

fn token_snapshot() -> Value {
    unsafe {
        let mut token = HANDLE::default();
        if let Err(error) = OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) {
            return json!({ "error": windows_error(&error) });
        }
        let elevated = match token_information::<TOKEN_ELEVATION>(token, TokenElevation) {
            Ok(info) => json!(info.TokenIsElevated != 0),
            Err(error) => json!({ "error": windows_error(&error) }),
        };
        let elevation_type = match token_information::<u32>(token, TokenElevationType) {
            Ok(value) => json!({ "value": value, "name": match value {
                1 => "default",
                2 => "full",
                3 => "limited",
                _ => "unknown",
            }}),
            Err(error) => json!({ "error": windows_error(&error) }),
        };
        let ui_access = match token_information::<u32>(token, TokenUIAccess) {
            Ok(value) => json!(value != 0),
            Err(error) => json!({ "error": windows_error(&error) }),
        };
        let integrity = token_integrity(token);
        let _ = CloseHandle(token);
        json!({
            "elevated": elevated,
            "elevation_type": elevation_type,
            "integrity": integrity,
            "ui_access": ui_access,
        })
    }
}

fn token_information<T: Default>(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
) -> windows::core::Result<T> {
    let mut value = T::default();
    let mut returned = 0;
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some((&mut value as *mut T).cast()),
            size_of::<T>() as u32,
            &mut returned,
        )?;
    }
    Ok(value)
}

fn token_integrity(token: HANDLE) -> Value {
    unsafe {
        let mut bytes = 0;
        let probe = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut bytes);
        if (bytes as usize) < size_of::<TOKEN_MANDATORY_LABEL>() {
            return match probe {
                Err(error) => json!({ "error": windows_error(&error) }),
                Ok(()) => json!({ "error": "token integrity has an undersized buffer" }),
            };
        }
        // usize storage preserves the alignment of TOKEN_MANDATORY_LABEL and its SID.
        let mut storage = vec![0_usize; (bytes as usize).div_ceil(size_of::<usize>())];
        if let Err(error) = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(storage.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        ) {
            return json!({ "error": windows_error(&error) });
        }
        let mandatory = &*storage.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let sid = mandatory.Label.Sid;
        if !IsValidSid(sid).as_bool() {
            return json!({ "error": "token integrity SID is invalid" });
        }
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return json!({ "error": "token integrity SID has no subauthority" });
        }
        let rid = *GetSidSubAuthority(sid, u32::from(count - 1));
        let name = match rid {
            0x0000..0x1000 => "untrusted",
            0x1000..0x2000 => "low",
            0x2000..0x2100 => "medium",
            0x2100..0x3000 => "medium_plus",
            0x3000..0x4000 => "high",
            0x4000..0x5000 => "system",
            0x5000.. => "protected_process",
        };
        json!({ "rid": rid, "rid_hex": format!("0x{rid:04X}"), "name": name })
    }
}

// RtlGetVersion avoids GetVersionEx's application-manifest-dependent version value.
// Keep this small ntdll query local instead of requiring WDK features in the app.
#[repr(C)]
struct RtlOsVersionInfo {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform_id: u32,
    service_pack: [u16; 128],
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(info: *mut RtlOsVersionInfo) -> i32;
}

fn os_version() -> Value {
    let mut info = RtlOsVersionInfo {
        size: size_of::<RtlOsVersionInfo>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform_id: 0,
        service_pack: [0; 128],
    };
    let status = unsafe { RtlGetVersion(&mut info) };
    if status < 0 {
        json!({ "source": "RtlGetVersion", "ntstatus": format!("0x{:08X}", status as u32) })
    } else {
        json!({
            "source": "RtlGetVersion",
            "major": info.major,
            "minor": info.minor,
            "build": info.build,
            "platform_id": info.platform_id,
        })
    }
}
