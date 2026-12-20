//! Owned Windows handles, protected files and bounded waits used by the coordinator.
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{Read, Write},
    os::windows::{ffi::OsStrExt, io::FromRawHandle},
    path::Path,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        Storage::FileSystem::*,
        System::{Com::CoCreateGuid, SystemInformation::GetSystemTimeAsFileTime, Threading::*},
    },
    core::{PCWSTR, PWSTR},
};

mod preparation;
pub use preparation::PreparationReceipt;

pub struct Handle(pub HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: This wrapper owns one successfully opened kernel handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
pub struct Descriptor(PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: Security descriptors returned below use LocalAlloc storage.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}
pub fn wide(value: impl AsRef<std::ffi::OsStr>) -> Result<Vec<u16>> {
    let mut out: Vec<_> = value.as_ref().encode_wide().collect();
    ensure!(!out.contains(&0), "embedded NUL in native parameter");
    out.push(0);
    Ok(out)
}
impl Descriptor {
    pub fn new(sddl: &str) -> Result<Self> {
        let text = wide(sddl)?;
        let mut pointer = PSECURITY_DESCRIPTOR::default();
        // SAFETY: The terminated SDDL buffer remains valid; Windows allocates the output.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(text.as_ptr()),
                1,
                &mut pointer,
                None,
            )?;
        }
        Ok(Self(pointer))
    }
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
    fn dacl(&self) -> Result<*mut ACL> {
        let mut present = false.into();
        let mut defaulted = false.into();
        let mut acl = std::ptr::null_mut();
        // SAFETY: The descriptor owns a complete native security descriptor.
        unsafe {
            GetSecurityDescriptorDacl(self.0, &mut present, &mut acl, &mut defaulted)?;
        }
        ensure!(
            present.as_bool() && !acl.is_null(),
            "missing protected DACL"
        );
        Ok(acl)
    }
}
pub const PRIVATE: &str = "O:SYG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)";
pub fn file_acl(readers: &[&str], directory: bool) -> String {
    let inheritance = if directory { "OICI" } else { "" };
    let mut sddl = format!("O:SYG:SYD:P(A;{inheritance};FA;;;SY)(A;{inheritance};FA;;;BA)");
    for sid in readers {
        sddl += &format!("(A;{inheritance};GRGX;;;{sid})");
    }
    sddl
}
pub fn no_reparse(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "an absolute path is required");
    for ancestor in path.ancestors() {
        if ancestor.exists() {
            let text = wide(ancestor)?;
            // SAFETY: The path is terminated and remains live for this query.
            let attrs = unsafe { GetFileAttributesW(PCWSTR(text.as_ptr())) };
            ensure!(
                attrs != INVALID_FILE_ATTRIBUTES && attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
                "reparse/unreadable installation path: {}",
                ancestor.display()
            );
        }
    }
    Ok(())
}
fn sid_text(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: Callers pass a validated SID from a native token/descriptor.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
    }
    // SAFETY: The successful conversion returns terminated UTF-16 LocalAlloc storage.
    let result = unsafe { text.to_string() };
    // SAFETY: The conversion allocation is freed once, after reading it.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
    }
    Ok(result?)
}
pub fn protected(path: &Path) -> Result<()> {
    protected_writer(path, None)
}
/// Receipt files alone permit the exact provider service to write their content,
/// never their owner, ACL, parent or replacement path.
pub fn protected_writer(path: &Path, writer: Option<&str>) -> Result<()> {
    no_reparse(path)?;
    let installer = account_sid("NT SERVICE\\TrustedInstaller")?;
    for parent in path.ancestors().skip(1) {
        check_acl(parent, false, 0x500d_0040, &installer, None)?;
    }
    check_acl(path, true, 0x500d_0156, &installer, writer)
}
fn check_acl(
    path: &Path,
    require_protected: bool,
    writes: u32,
    installer: &str,
    writer: Option<&str>,
) -> Result<()> {
    let text = wide(path)?;
    let mut owner = PSID::default();
    let mut dacl = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Native output pointers are writable; GetNamedSecurityInfo allocates the descriptor.
    unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(text.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            &mut descriptor,
        )
        .ok()?;
    }
    let descriptor = Descriptor(descriptor);
    let owner = sid_text(owner)?;
    ensure!(
        matches!(owner.as_str(), "S-1-5-18" | "S-1-5-32-544")
            || !require_protected && owner == installer,
        "path is not owned by SYSTEM/Administrators: {}",
        path.display()
    );
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: The descriptor is live and native outputs are writable.
    unsafe {
        GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision)?;
    }
    ensure!(
        (!require_protected || control & SE_DACL_PROTECTED.0 != 0) && !dacl.is_null(),
        "path must have a protected non-null DACL: {}",
        path.display()
    );
    // SAFETY: The ACL is a validated subobject of the live descriptor.
    for index in 0..unsafe { (*dacl).AceCount } {
        let mut ace = std::ptr::null_mut();
        // SAFETY: Native ACL bounds index and returns one ACE inside the allocation.
        unsafe {
            GetAce(dacl, u32::from(index), &mut ace)?;
        }
        // SAFETY: Each ACE begins with ACE_HEADER.
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        // Standard allow/deny ACEs are the only supported policy for owned run inputs.
        ensure!(
            matches!(header.AceType, 0 | 1),
            "unsupported ACE in protected input"
        );
        if header.AceType == 0 && header.AceFlags & 8 == 0 {
            // SAFETY: ACCESS_ALLOWED_ACE layout is selected by the checked ACE type.
            let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
            let sid = PSID((&raw const allowed.SidStart).cast_mut().cast());
            // Generic write/all, delete, DACL/owner changes and filesystem write bits.
            if allowed.Mask & writes != 0 {
                let sid = sid_text(sid)?;
                ensure!(
                    matches!(sid.as_str(), "S-1-5-18" | "S-1-5-32-544")
                        || !require_protected && sid == installer
                        || writer == Some(sid.as_str()) && allowed.Mask & !0x0012_019f == 0,
                    "unprivileged identity may modify protected input: {}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}
pub fn create_directory(path: &Path, sddl: &str) -> Result<()> {
    no_reparse(path)?;
    protected(path.parent().context("directory needs a parent")?)?;
    let descriptor = Descriptor::new(sddl)?;
    let attrs = descriptor.attributes();
    let path = wide(path)?;
    // SAFETY: Path, self-relative descriptor and attributes remain valid for creation.
    unsafe {
        CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attrs))?;
    }
    Ok(())
}
pub fn new_file(path: &Path, bytes: &[u8], sddl: &str) -> Result<()> {
    no_reparse(path)?;
    protected(
        path.parent()
            .context("new file requires a protected parent")?,
    )?;
    let descriptor = Descriptor::new(sddl)?;
    let attrs = descriptor.attributes();
    let text = wide(path)?;
    // SAFETY: CREATE_NEW never overwrites; the explicit DACL applies at creation, no inherited handle.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(text.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ,
            Some(&attrs),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )?
    };
    // SAFETY: Successful CreateFile transfers this handle exactly once into File.
    let mut file = unsafe { File::from_raw_handle(handle.0) };
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
pub fn read(path: &Path, max: usize) -> Result<Vec<u8>> {
    no_reparse(path)?;
    let mut file = File::open(path)?;
    ensure!(
        file.metadata()?.is_file() && file.metadata()?.len() <= max as u64,
        "file exceeds configured bound: {}",
        path.display()
    );
    let mut out = Vec::new();
    (&mut file).take(max as u64 + 1).read_to_end(&mut out)?;
    ensure!(out.len() <= max, "file grew beyond configured bound");
    Ok(out)
}
pub fn journal(path: &Path, value: &crate::journal::Journal) -> Result<()> {
    value.validate()?;
    protected(path.parent().context("journal parent")?)?;
    let bytes = serde_json::to_vec_pretty(value)?;
    ensure!(bytes.len() <= 65536, "journal exceeds bound");
    let temporary = path.with_file_name(format!("journal-{}.tmp", uuid()?));
    new_file(&temporary, &bytes, PRIVATE)?;
    let from = wide(&temporary)?;
    let to = wide(path)?;
    // On Windows NTFS, MoveFileExW(MOVEFILE_REPLACE_EXISTING) transiently returns
    // ERROR_ACCESS_DENIED (5) or ERROR_SHARING_VIOLATION (32) when a directory watcher
    // (such as AnyRemoteServer) briefly holds a read handle to journal.json.
    let mut last_error = None;
    for attempt in 0..25u32 {
        // SAFETY: Both paths are in this protected owned directory; replacement is atomic and flushed.
        match unsafe {
            MoveFileExW(
                PCWSTR(from.as_ptr()),
                PCWSTR(to.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } {
            Ok(()) => return Ok(()),
            Err(error)
                if error.code() == windows::core::HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
                    || error.code()
                        == windows::core::HRESULT::from_win32(ERROR_SHARING_VIOLATION.0) =>
            {
                last_error = Some(error);
                if attempt < 24 {
                    std::thread::sleep(Duration::from_millis(10 + u64::from(attempt).min(5) * 5));
                }
            }
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                return Err(error.into());
            }
        }
    }
    let _ = std::fs::remove_file(&temporary);
    Err(last_error.expect("retry loop records error").into())
}
pub fn uuid() -> Result<String> {
    // SAFETY: GUID generation takes no borrowed pointers and initializes its result.
    Ok(format!("{:?}", unsafe { CoCreateGuid()? }))
}
pub fn now_100ns() -> u64 {
    // SAFETY: This clock query returns a FILETIME by value.
    let time = unsafe { GetSystemTimeAsFileTime() };
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}
pub fn process_created(handle: HANDLE) -> Result<u64> {
    let (mut created, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: handle grants process query; all FILETIME output locations are valid.
    unsafe {
        GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user)?;
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}
pub fn process_alive(pid: u32, created: u64) -> Result<bool> {
    // SAFETY: Query/wait only; an explicit PID is never reused as authority by itself.
    let opened = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    };
    let handle = match opened {
        Ok(handle) => Handle(handle),
        Err(error)
            if error.code() == windows::core::HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    if process_created(handle.0)? != created {
        return Ok(false);
    }
    Ok(!signaled(handle.0)?)
}
pub fn signaled(handle: HANDLE) -> Result<bool> {
    // SAFETY: Callers retain the waitable handle for the duration of the query.
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(windows::core::Error::from_thread().into()),
    }
}
pub fn signal(handle: HANDLE) -> Result<()> {
    // SAFETY: The event was opened/created with EVENT_MODIFY_STATE and is still live.
    unsafe {
        SetEvent(handle)?;
    }
    Ok(())
}
pub fn wait(handles: &[HANDLE], deadline: Option<Instant>) -> Result<usize> {
    let milliseconds = deadline.map_or(INFINITE, |limit| {
        limit
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(u32::MAX - 1)) as u32
    });
    // SAFETY: Every handle is kept alive by the caller; the list is nonempty and bounded.
    let result = unsafe { WaitForMultipleObjects(handles, false, milliseconds) };
    ensure!(
        result != WAIT_TIMEOUT,
        "native confirmation deadline exceeded"
    );
    if result == WAIT_FAILED {
        return Err(windows::core::Error::from_thread().into());
    }
    let index = result.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
    ensure!(index < handles.len(), "unexpected native wait result");
    Ok(index)
}
pub fn event(name: &str, peers: &[(&str, u32)], manual_reset: bool) -> Result<Handle> {
    let mut sddl = String::from("O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)");
    for (sid, access) in peers {
        sddl += &format!("(A;;0x{access:x};;;{sid})");
    }
    let descriptor = Descriptor::new(&sddl)?;
    let attrs = descriptor.attributes();
    let name = wide(name)?;
    // SAFETY: The terminated name and descriptor remain live; no handle inheritance.
    unsafe {
        SetLastError(ERROR_SUCCESS);
        let handle = Handle(CreateEventW(
            Some(&attrs),
            manual_reset,
            false,
            PCWSTR(name.as_ptr()),
        )?);
        ensure!(
            GetLastError() != ERROR_ALREADY_EXISTS,
            "named event already exists; refusing adoption"
        );
        Ok(handle)
    }
}
pub fn open_event(name: &str, modify: bool) -> Result<Handle> {
    let name = wide(name)?;
    // SAFETY: The terminated event name remains live, only wait and optional signal rights requested.
    Ok(Handle(unsafe {
        OpenEventW(
            SYNCHRONIZATION_SYNCHRONIZE
                | if modify {
                    EVENT_MODIFY_STATE
                } else {
                    SYNCHRONIZATION_ACCESS_RIGHTS(0)
                },
            false,
            PCWSTR(name.as_ptr()),
        )?
    }))
}
pub fn account_sid(account: &str) -> Result<String> {
    let account = wide(account)?;
    let mut sid_bytes = 0;
    let mut domain_units = 0;
    let mut kind = SID_NAME_USE::default();
    // SAFETY: The first call only obtains native buffer lengths.
    unsafe {
        let _ = LookupAccountNameW(
            None,
            PCWSTR(account.as_ptr()),
            None,
            &mut sid_bytes,
            None,
            &mut domain_units,
            &mut kind,
        );
    }
    ensure!(
        sid_bytes > 0 && sid_bytes <= 65536 && domain_units <= 65536,
        "invalid account lookup size"
    );
    let mut sid = vec![0usize; (sid_bytes as usize).div_ceil(size_of::<usize>())];
    let mut domain = vec![0u16; domain_units as usize];
    // SAFETY: The aligned SID/domain buffers cover the queried lengths.
    unsafe {
        LookupAccountNameW(
            None,
            PCWSTR(account.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_bytes,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_units,
            &mut kind,
        )?;
    }
    sid_text(PSID(sid.as_mut_ptr().cast()))
}
pub fn require_system() -> Result<()> {
    let mut token = HANDLE::default();
    // SAFETY: The pseudo process handle is valid; an owned token handle is returned.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
    }
    let token = Handle(token);
    let mut bytes = 0;
    // SAFETY: This size probe does not access a null output buffer.
    unsafe {
        let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut bytes);
    }
    ensure!(
        bytes > 0 && bytes <= 65536,
        "invalid process token identity"
    );
    let mut data = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: The aligned buffer covers the native structure and SID.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(data.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )?;
    }
    // SAFETY: The successful query initialized TOKEN_USER and its SID in this live buffer.
    let user = unsafe { &*data.as_ptr().cast::<TOKEN_USER>() };
    ensure!(
        sid_text(user.User.Sid)? == "S-1-5-18",
        "this command requires LocalSystem"
    );
    Ok(())
}
pub fn grant_controller_queries(service: &str, user: &str) -> Result<()> {
    let descriptor = Descriptor::new(&format!(
        "O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x101000;;;{service})(A;;0x101000;;;{user})"
    ))?;
    // SAFETY: The current process is owned by SYSTEM; descriptor is valid for the synchronous call.
    unsafe {
        SetSecurityInfo(
            GetCurrentProcess(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(descriptor.dacl()?),
            None,
        )
        .ok()?;
    }
    Ok(())
}
pub fn enable_session_privileges() -> Result<()> {
    let mut token = HANDLE::default();
    // SAFETY: Current process is verified LocalSystem; token is owned by this wrapper.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )?;
    }
    let token = Handle(token);
    for name in [
        "SeTcbPrivilege",
        "SeAssignPrimaryTokenPrivilege",
        "SeIncreaseQuotaPrivilege",
    ] {
        let name = wide(name)?;
        let mut luid = LUID::default();
        // SAFETY: The terminated privilege name and output LUID are valid.
        unsafe {
            LookupPrivilegeValueW(None, PCWSTR(name.as_ptr()), &mut luid)?;
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        // SAFETY: This process owns its token and requests only these explicit session capabilities.
        unsafe {
            SetLastError(ERROR_SUCCESS);
            AdjustTokenPrivileges(token.0, false, Some(&privileges), 0, None, None)?;
            ensure!(
                GetLastError() != ERROR_NOT_ALL_ASSIGNED,
                "SYSTEM token does not contain a required session privilege"
            );
        }
    }
    Ok(())
}
pub const CONFIRM: Duration = Duration::from_secs(30);

#[path = "native/credential.rs"]
pub mod credential;
