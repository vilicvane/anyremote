//! Private broker peer authentication and protected executable lifetime.
//!
//! Shared by the Medium host and the High helper. A PID or a command-line path
//! is only a claim: every peer retains the original process and token handles.
use crate::broker_protocol::{LoginFacts, ProcessKey, TokenFacts};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    sync::Arc,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        Storage::FileSystem::*,
        System::{JobObjects::IsProcessInJob, StationsAndDesktops::*, Threading::*},
    },
    core::{BOOL, PCWSTR, PWSTR},
};

/// Native process lifetime, including its actual queried image path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub created_100ns: u64,
    pub image: PathBuf,
}

/// Facts obtained from a retained native primary token, never from the wire.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenIdentity {
    pub user_sid: String,
    pub logon_sid: String,
    pub session_id: u32,
    pub authentication_id: u64,
    pub integrity_rid: u32,
    pub elevation_type: i32,
    pub elevated: bool,
    pub ui_access: bool,
}

/// The two UAC authentication identities and their shared WTS logon lifetime.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkedLogin {
    pub host: ProcessKey,
    pub helper: ProcessKey,
    pub medium: TokenFacts,
    pub high: TokenFacts,
    pub user_sid: String,
    pub logon_sid: String,
    pub session_id: u32,
    pub wts_logon_time_100ns: i64,
    pub medium_authentication_id: u64,
    pub high_authentication_id: u64,
}

/// Query/synchronize-only process ownership; contains no native UI objects.
pub struct Peer {
    process: Arc<OwnedHandle>,
    token_handle: OwnedHandle,
    identity: ProcessIdentity,
    token: TokenIdentity,
}

impl Peer {
    pub fn current() -> Result<Arc<Self>> {
        // SAFETY: This query returns the current PID without borrowing memory.
        let pid = unsafe { GetCurrentProcessId() };
        Self::open_pid(pid)
    }

    pub fn open(expected: &ProcessIdentity) -> Result<Arc<Self>> {
        let peer = Self::open_pid(expected.pid)?;
        ensure!(
            peer.identity.created_100ns == expected.created_100ns
                && process_matches_file(peer.handle(), &expected.image)?,
            "peer lifetime/image changed"
        );
        Ok(peer)
    }

    fn open_pid(pid: u32) -> Result<Arc<Self>> {
        ensure!(pid != 0, "a nonzero peer PID is required");
        // SAFETY: The requested rights cannot terminate, write or impersonate the peer.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?
        };
        // SAFETY: OpenProcess transferred exactly one owned process handle.
        unsafe { Self::from_handle(handle) }
    }

    /// Take the exact process handle returned by the local elevation launch.
    ///
    /// # Safety
    /// `handle` must be an owned, non-pseudo process handle granting query and
    /// synchronize rights. Ownership transfers even when validation fails.
    pub unsafe fn from_handle(handle: HANDLE) -> Result<Arc<Self>> {
        ensure!(!handle.is_invalid(), "invalid process handle");
        // SAFETY: The caller transfers this owned handle according to the contract.
        Self::from_owned_handle(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    pub fn from_owned_handle(process: OwnedHandle) -> Result<Arc<Self>> {
        Self::from_retained_handle(Arc::new(process))
    }

    /// Share the original creation handle so a failed identity query cannot
    /// discard the creator's remaining ability to observe natural child exit.
    pub fn from_retained_handle(process: Arc<OwnedHandle>) -> Result<Arc<Self>> {
        let handle = raw(&process);
        // SAFETY: The retained handle is a process handle with query access.
        let pid = unsafe { GetProcessId(handle) };
        ensure!(pid != 0, "cannot query process identity");
        let identity = ProcessIdentity {
            pid,
            created_100ns: process_created(handle)?,
            image: process_image(handle)?,
        };
        let token_handle = process_token(handle)?;
        let token = token_identity(raw(&token_handle), TokenSource::Process)?;
        let peer = Arc::new(Self {
            process,
            token_handle,
            identity,
            token,
        });
        ensure!(peer.is_alive()?, "peer already exited");
        Ok(peer)
    }

    pub fn identity(&self) -> &ProcessIdentity {
        &self.identity
    }
    pub fn token(&self) -> &TokenIdentity {
        &self.token
    }
    pub fn handle(&self) -> HANDLE {
        raw(&self.process)
    }

    pub fn is_alive(&self) -> Result<bool> {
        // SAFETY: This nonblocking wait borrows the retained original process.
        match unsafe { WaitForSingleObject(self.handle(), 0) } {
            WAIT_TIMEOUT => Ok(true),
            WAIT_OBJECT_0 => Ok(false),
            _ => Err(windows::core::Error::from_thread().into()),
        }
    }

    pub fn require_no_job(&self) -> Result<()> {
        ensure!(self.is_alive()?, "input owner exited before Job admission");
        reject_job(self.handle())
    }

    /// Actual exit status from this retained lifetime, never a wire assertion.
    pub fn exit_code(&self) -> Result<u32> {
        ensure!(!self.is_alive()?, "peer exit is not yet observed");
        let mut code = 0;
        // SAFETY: The retained process handle grants query access.
        unsafe {
            GetExitCodeProcess(self.handle(), &mut code)?;
        }
        Ok(code)
    }

    /// One lifetime waiter per peer; never runs on either native input actor.
    pub async fn wait_for_exit(self: Arc<Self>) -> Result<()> {
        ensure!(
            wait_handle(self.process.clone(), None).await?,
            "unexpected process wait timeout"
        );
        Ok(())
    }

    fn revalidate_token(&self) -> Result<()> {
        ensure!(self.is_alive()?, "peer exited before authentication");
        let current = process_token(self.handle())?;
        ensure!(
            token_identity(raw(&current), TokenSource::Process)? == self.token,
            "peer primary token changed"
        );
        Ok(())
    }
}

pub fn verify_medium_host(host: &Peer) -> Result<()> {
    host.revalidate_token()?;
    require_medium(host.token())?;
    ensure_default_desktop()?;
    Ok(())
}

/// Authenticate the actual native linked-token pair, in both directions.
pub fn verify_linked_pair(host: &Peer, broker: &Peer) -> Result<LinkedLogin> {
    host.revalidate_token()?;
    broker.revalidate_token()?;
    require_medium(host.token())?;
    require_high(broker.token())?;
    let host_link = linked_token(raw(&host.token_handle))?;
    let broker_link = linked_token(raw(&broker.token_handle))?;
    validate_pair(
        host.token(),
        broker.token(),
        &token_identity(raw(&host_link), TokenSource::Linked)?,
        &token_identity(raw(&broker_link), TokenSource::Linked)?,
    )?;
    ensure_default_desktop()?;
    let session = anyremote_windows_session::Session::current()?;
    let snapshot = session.read()?;
    ensure!(
        session.identity().session_id == host.token.session_id
            && session.identity().user_sid == host.token.user_sid
            && snapshot.logon_time_100ns > 0
            && snapshot.logon_time_100ns as u64 <= host.identity.created_100ns
            && snapshot.logon_time_100ns as u64 <= broker.identity.created_100ns,
        "peer is outside the original interactive WTS login"
    );
    Ok(LinkedLogin {
        host: ProcessKey {
            pid: host.identity.pid,
            created_100ns: host.identity.created_100ns,
        },
        helper: ProcessKey {
            pid: broker.identity.pid,
            created_100ns: broker.identity.created_100ns,
        },
        medium: protocol_token(host.token(), snapshot.logon_time_100ns),
        high: protocol_token(broker.token(), snapshot.logon_time_100ns),
        user_sid: host.token.user_sid.clone(),
        logon_sid: host.token.logon_sid.clone(),
        session_id: host.token.session_id,
        wts_logon_time_100ns: snapshot.logon_time_100ns,
        medium_authentication_id: host.token.authentication_id,
        high_authentication_id: broker.token.authentication_id,
    })
}

fn protocol_token(token: &TokenIdentity, logon_time_100ns: i64) -> TokenFacts {
    TokenFacts {
        login: LoginFacts {
            session_id: token.session_id,
            user_sid: token.user_sid.clone(),
            authentication_id: token.authentication_id,
            logon_time_100ns,
        },
        logon_sid: token.logon_sid.clone(),
        integrity_rid: token.integrity_rid,
        elevated: token.elevated,
        elevation_type: token.elevation_type as u32,
        ui_access: token.ui_access,
    }
}

fn require_medium(token: &TokenIdentity) -> Result<()> {
    ensure!(
        token.session_id != 0
            && token.integrity_rid == 8192
            && !token.elevated
            && !token.ui_access
            && token.elevation_type == TokenElevationTypeLimited.0,
        "broker host must be the non-elevated Medium half of a split-token login"
    );
    Ok(())
}

fn require_high(token: &TokenIdentity) -> Result<()> {
    ensure!(
        token.session_id != 0
            && token.integrity_rid == 12288
            && token.elevated
            && !token.ui_access
            && token.elevation_type == TokenElevationTypeFull.0,
        "broker must be the High half of a split-token login"
    );
    Ok(())
}

fn validate_pair(
    medium: &TokenIdentity,
    high: &TokenIdentity,
    medium_link: &TokenIdentity,
    high_link: &TokenIdentity,
) -> Result<()> {
    require_medium(medium)?;
    require_high(high)?;
    ensure!(
        medium.user_sid == high.user_sid && medium.session_id == high.session_id,
        "elevation changed the user or Windows session"
    );
    ensure!(
        medium_link == high && high_link == medium,
        "peer tokens are not the same native linked UAC pair"
    );
    Ok(())
}

/// The final input owner rejects every Job association, regardless of origin.
pub fn reject_inherited_job() -> Result<()> {
    // SAFETY: Borrow the current-process pseudo-handle for a query only.
    reject_job(unsafe { GetCurrentProcess() })
}

fn reject_job(process: HANDLE) -> Result<()> {
    let mut in_job = false.into();
    // SAFETY: The retained/pseudo process is borrowed; only one BOOL is written.
    unsafe {
        IsProcessInJob(process, None, &mut in_job)?;
    }
    ensure!(!in_job.as_bool(), "input broker is associated with a Job");
    Ok(())
}

/// The fixed child must preserve all observed High login/token restrictions.
pub fn verify_high_child(bootstrap: &Peer, owner: &Peer) -> Result<()> {
    bootstrap.revalidate_token()?;
    owner.revalidate_token()?;
    require_high(bootstrap.token())?;
    require_high(owner.token())?;
    ensure!(
        bootstrap.token() == owner.token(),
        "bootstrap/owner High login differs"
    );
    Ok(())
}

pub fn ensure_default_desktop() -> Result<()> {
    // SAFETY: These calls borrow the current process station and thread desktop.
    let (station, desktop) = unsafe {
        (
            GetProcessWindowStation()?,
            GetThreadDesktop(GetCurrentThreadId())?,
        )
    };
    ensure!(
        object_name(HANDLE(station.0))?.eq_ignore_ascii_case("WinSta0")
            && object_name(HANDLE(desktop.0))?.eq_ignore_ascii_case("Default"),
        "input broker requires its original WinSta0\\Default desktop"
    );
    // SAFETY: This opens the currently active input desktop for name observation
    // only. Access denied on the security desktop is a refusal, never a fallback.
    let active = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)? };
    let active_name = object_name(HANDLE(active.0));
    // SAFETY: The just-opened desktop is closed after its bounded name query.
    unsafe {
        CloseDesktop(active)?;
    }
    ensure!(
        active_name?.eq_ignore_ascii_case("Default"),
        "original Default desktop is not active"
    );
    Ok(())
}

fn object_name(object: HANDLE) -> Result<String> {
    let mut bytes = 0;
    // SAFETY: Sizing query only writes the required buffer length.
    unsafe {
        let _ = GetUserObjectInformationW(object, UOI_NAME, None, 0, Some(&mut bytes));
    }
    ensure!(
        bytes > 0 && bytes <= 65536 && bytes % 2 == 0,
        "invalid desktop/station name size"
    );
    let mut text = vec![0u16; bytes as usize / 2];
    // SAFETY: The writable UTF-16 buffer covers the returned byte count.
    unsafe {
        GetUserObjectInformationW(
            object,
            UOI_NAME,
            Some(text.as_mut_ptr().cast()),
            bytes,
            Some(&mut bytes),
        )?;
    }
    let end = text
        .iter()
        .position(|&unit| unit == 0)
        .context("unterminated desktop name")?;
    Ok(String::from_utf16(&text[..end])?)
}

fn process_token(process: HANDLE) -> Result<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: The process is retained and the output token handle is writable.
    unsafe {
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
    }
    // SAFETY: OpenProcessToken returned this uniquely owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(token.0) })
}

fn linked_token(token: HANDLE) -> Result<OwnedHandle> {
    let info = token_info(token, TokenLinkedToken)?;
    let linked: TOKEN_LINKED_TOKEN = info.value()?;
    ensure!(!linked.LinkedToken.is_invalid(), "missing linked token");
    // SAFETY: TokenLinkedToken transfers a new owned linked-token handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(linked.LinkedToken.0) })
}

struct TokenBuffer(Vec<usize>);
impl TokenBuffer {
    fn value<T: Copy>(&self) -> Result<T> {
        ensure!(
            self.0.len() * size_of::<usize>() >= size_of::<T>(),
            "undersized token result"
        );
        // SAFETY: The caller selects the documented type for the queried class;
        // native pointer-aligned storage covers the complete structure.
        Ok(unsafe { self.0.as_ptr().cast::<T>().read() })
    }
}

fn token_info(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Result<TokenBuffer> {
    let mut bytes = 0;
    // SAFETY: This probe only writes the required byte count.
    unsafe {
        let _ = GetTokenInformation(token, class, None, 0, &mut bytes);
    }
    ensure!(
        bytes > 0 && bytes <= 65536,
        "invalid token information size"
    );
    let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: Native-aligned storage covers the requested output length.
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some(storage.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )?;
    }
    Ok(TokenBuffer(storage))
}

#[derive(Clone, Copy)]
enum TokenSource {
    Process,
    Linked,
}

fn token_identity(token: HANDLE, source: TokenSource) -> Result<TokenIdentity> {
    let statistics: TOKEN_STATISTICS = token_info(token, TokenStatistics)?.value()?;
    match source {
        TokenSource::Process => ensure!(
            statistics.TokenType == TokenPrimary,
            "peer requires a primary process token"
        ),
        // Windows may return the elevated linked identity as an identification
        // impersonation token to a Medium caller. Read its native facts only;
        // never impersonate, duplicate, launch with, or compare authority from
        // that handle. The other peer's actual process token remains Primary.
        TokenSource::Linked => ensure!(
            statistics.TokenType == TokenPrimary || statistics.TokenType == TokenImpersonation,
            "unsupported native linked token kind"
        ),
    }
    // A normal UAC Limited token is filtered, so TokenHasRestrictions is not
    // the right predicate. AppContainer and actual restricting-SID sandboxes
    // are outside this stage's supported interactive split-token contract.
    require_token_scope(
        token_info(token, TokenIsAppContainer)?.value::<u32>()? != 0,
        token_info(token, TokenRestrictedSids)?.value::<u32>()?,
    )?;
    let user_buffer = token_info(token, TokenUser)?;
    let label_buffer = token_info(token, TokenIntegrityLevel)?;
    let groups = token_info(token, TokenGroups)?;
    let user: TOKEN_USER = user_buffer.value()?;
    let label: TOKEN_MANDATORY_LABEL = label_buffer.value()?;
    let group_header: TOKEN_GROUPS = groups.value()?;
    let length = std::mem::offset_of!(TOKEN_GROUPS, Groups)
        + group_header.GroupCount as usize * size_of::<SID_AND_ATTRIBUTES>();
    ensure!(
        length <= groups.0.len() * size_of::<usize>(),
        "invalid token group bounds"
    );
    // SAFETY: The variable array length was checked against the live allocation.
    let entries = unsafe {
        std::slice::from_raw_parts(
            groups
                .0
                .as_ptr()
                .cast::<u8>()
                .add(std::mem::offset_of!(TOKEN_GROUPS, Groups))
                .cast::<SID_AND_ATTRIBUTES>(),
            group_header.GroupCount as usize,
        )
    };
    const LOGON_GROUP: u32 = 0xc000_0000; // SE_GROUP_LOGON_ID
    let logons: Vec<_> = entries
        .iter()
        .filter(|entry| entry.Attributes & LOGON_GROUP == LOGON_GROUP)
        .collect();
    ensure!(
        logons.len() == 1,
        "token must identify exactly one interactive logon SID"
    );
    // SAFETY: Windows returned a valid SID in the retained mandatory-label buffer.
    let rid = unsafe {
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        ensure!(count > 0, "missing integrity RID");
        *GetSidSubAuthority(label.Label.Sid, u32::from(count - 1))
    };
    Ok(TokenIdentity {
        user_sid: sid_text(user.User.Sid)?,
        logon_sid: sid_text(logons[0].Sid)?,
        session_id: token_info(token, TokenSessionId)?.value::<u32>()?,
        authentication_id: (u64::from(statistics.AuthenticationId.HighPart as u32) << 32)
            | u64::from(statistics.AuthenticationId.LowPart),
        integrity_rid: rid,
        elevation_type: token_info(token, TokenElevationType)?
            .value::<TOKEN_ELEVATION_TYPE>()?
            .0,
        elevated: token_info(token, TokenElevation)?
            .value::<TOKEN_ELEVATION>()?
            .TokenIsElevated
            != 0,
        ui_access: token_info(token, TokenUIAccess)?.value::<u32>()? != 0,
    })
}

fn require_token_scope(app_container: bool, restricting_sids: u32) -> Result<()> {
    ensure!(
        !app_container && restricting_sids == 0,
        "AppContainer/restricting-SID tokens are not supported input peers"
    );
    Ok(())
}

pub(crate) fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// A canceled async wait signals its private event, releasing the blocking
/// waiter promptly. In particular, losing a Ready/process-exit select cannot
/// leave an infinite blocking task that stalls Tokio runtime shutdown.
pub(crate) async fn wait_handle(
    handle: Arc<OwnedHandle>,
    timeout: Option<Duration>,
) -> Result<bool> {
    let milliseconds = match timeout {
        Some(timeout) => {
            let value =
                u32::try_from(timeout.as_millis()).context("native wait deadline exceeds range")?;
            ensure!(value != INFINITE, "finite native wait cannot use INFINITE");
            value
        }
        None => INFINITE,
    };
    // SAFETY: Unnamed, noninheritable manual-reset event is private to this wait.
    let cancel = unsafe { CreateEventW(None, true, false, PCWSTR::null())? };
    // SAFETY: CreateEvent returned this owned handle.
    let cancel = Arc::new(unsafe { OwnedHandle::from_raw_handle(cancel.0) });
    struct CancelOnDrop(Arc<OwnedHandle>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            // SAFETY: The retained cancellation event grants signal access.
            unsafe {
                let _ = SetEvent(raw(&self.0));
            }
        }
    }
    let _cancel_on_drop = CancelOnDrop(cancel.clone());
    tokio::task::spawn_blocking(move || {
        let handles = [raw(&cancel), raw(&handle)];
        // SAFETY: Both handles stay retained in this closure until the wait ends.
        match unsafe { WaitForMultipleObjects(&handles, false, milliseconds) } {
            result if result.0 == WAIT_OBJECT_0.0 + 1 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            WAIT_OBJECT_0 => anyhow::bail!("native waiter canceled"),
            _ => Err(windows::core::Error::from_thread().into()),
        }
    })
    .await
    .context("native waiter failed")?
}

pub(crate) fn wide(value: impl AsRef<OsStr>) -> Result<Vec<u16>> {
    let mut text: Vec<_> = value.as_ref().encode_wide().collect();
    ensure!(!text.contains(&0), "embedded NUL in native argument");
    text.push(0);
    Ok(text)
}

fn process_created(handle: HANDLE) -> Result<u64> {
    let (mut created, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: The retained process grants query and all outputs are valid.
    unsafe {
        GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user)?;
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn process_image(handle: HANDLE) -> Result<PathBuf> {
    Ok(PathBuf::from(process_image_name(
        handle,
        PROCESS_NAME_WIN32,
    )?))
}

fn process_image_name(handle: HANDLE, format: PROCESS_NAME_FORMAT) -> Result<String> {
    let mut path = vec![0u16; 32768];
    let mut length = path.len() as u32;
    // SAFETY: The retained process grants limited query and the output covers length units.
    unsafe {
        QueryFullProcessImageNameW(handle, format, PWSTR(path.as_mut_ptr()), &mut length)?;
    }
    Ok(String::from_utf16(&path[..length as usize])?)
}

fn process_matches_file(process: HANDLE, expected: &Path) -> Result<bool> {
    ensure!(
        expected.is_absolute()
            && !expected
                .components()
                .any(|part| matches!(part, Component::ParentDir)),
        "peer image requires an absolute normalized path"
    );
    let handle = open_image_file(expected)?;
    process_matches_retained_file(
        process,
        raw(&handle),
        &file_name(raw(&handle), VOLUME_NAME_NT)?,
    )
}

fn open_image_file(path: &Path) -> Result<OwnedHandle> {
    let name = wide(path)?;
    // SAFETY: Open existing file metadata only, without permitting deletion of
    // this opened file. InstalledBinary separately retains every ancestor.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )?
    };
    // SAFETY: Successful CreateFile transferred one owned file handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn process_matches_retained_file(
    process: HANDLE,
    expected: HANDLE,
    expected_native: &str,
) -> Result<bool> {
    let native = process_image_name(process, PROCESS_NAME_NATIVE)?;
    ensure!(
        native.starts_with(r"\Device\"),
        "unsupported native process image path"
    );
    // QueryFullProcessImageName may retain an 8.3 spelling. Resolve the native
    // name through the object-manager root, never through a DOS drive mapping.
    // Both opened handles must identify the same file AND normalized NT path;
    // a matching name alone cannot substitute the retained expected file.
    let image = open_image_file(Path::new(&format!(r"\\?\GLOBALROOT{native}")))?;
    Ok(
        file_name(raw(&image), VOLUME_NAME_NT)?.eq_ignore_ascii_case(expected_native)
            && file_id(raw(&image))? == file_id(expected)?,
    )
}

fn file_id(file: HANDLE) -> Result<(u64, [u8; 16])> {
    let mut identity = FILE_ID_INFO::default();
    // SAFETY: The retained file handle grants metadata access and the output
    // points to a complete FILE_ID_INFO allocation of the documented size.
    unsafe {
        GetFileInformationByHandleEx(
            file,
            FileIdInfo,
            (&raw mut identity).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )?;
    }
    Ok((identity.VolumeSerialNumber, identity.FileId.Identifier))
}

fn file_name(handle: HANDLE, volume: GETFINALPATHNAMEBYHANDLE_FLAGS) -> Result<String> {
    let mut path = vec![0u16; 32768];
    // SAFETY: The retained file grants metadata access and the output buffer is valid.
    // FILE_NAME_NORMALIZED is zero; only the requested volume spelling is set.
    let length = unsafe { GetFinalPathNameByHandleW(handle, &mut path, volume) };
    ensure!(
        length > 0 && (length as usize) < path.len(),
        "cannot resolve retained executable path: {}",
        windows::core::Error::from_thread()
    );
    Ok(String::from_utf16(&path[..length as usize])?)
}

fn installation_drive(path: &Path) -> Result<u8> {
    ensure!(
        path.is_absolute(),
        "installation requires a local absolute drive path"
    );
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Ok(drive),
            _ => anyhow::bail!("UNC/device/volume-alias installation paths are unsupported"),
        },
        _ => anyhow::bail!("installation requires a local drive letter"),
    }
}

fn direct_disk_device(name: &str) -> bool {
    name.strip_prefix(r"\Device\HarddiskVolume")
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn local_fixed_volume(path: &Path) -> Result<String> {
    let drive = installation_drive(path)? as char;
    let root = wide(format!("{drive}:\\"))?;
    // SAFETY: The terminated root names only a drive-letter volume.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    ensure!(drive_type == 3, "installation must use a local fixed disk");
    let drive = wide(format!("{drive}:"))?;
    let mut target = vec![0u16; 32768];
    // SAFETY: Buffer is writable and the terminated DOS-device name is retained.
    let length = unsafe { QueryDosDeviceW(PCWSTR(drive.as_ptr()), Some(&mut target)) };
    ensure!(length > 0, "cannot resolve installation drive mapping");
    let end = target
        .iter()
        .position(|&unit| unit == 0)
        .context("unterminated drive mapping")?;
    let device = String::from_utf16(&target[..end])?;
    ensure!(
        direct_disk_device(&device),
        "SUBST/redirected/unknown installation drive is unsupported"
    );
    Ok(device)
}

fn validate_native_ancestors(names: &[String]) -> Result<()> {
    let leaf = names
        .first()
        .context("missing retained installation leaf")?;
    let device_end = leaf
        .strip_prefix(r"\Device\")
        .and_then(|rest| rest.find('\\'))
        .map(|offset| offset + r"\Device\".len())
        .context("installation leaf is not on a direct disk device")?;
    let device = &leaf[..device_end];
    ensure!(
        direct_disk_device(device),
        "unsupported native installation volume"
    );
    let mut expected = leaf.as_str();
    for (index, name) in names.iter().enumerate() {
        ensure!(
            name.trim_end_matches('\\').eq_ignore_ascii_case(expected),
            "retained installation ancestor {index} is not an ancestor of the original leaf"
        );
        if expected == device {
            ensure!(
                index + 1 == names.len(),
                "unexpected ancestors above installation volume"
            );
            return Ok(());
        }
        expected = expected
            .rsplit_once('\\')
            .context("missing native parent")?
            .0;
    }
    anyhow::bail!("retained installation ancestor chain does not reach its original volume")
}

fn sid_text(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: Callers retain the token/security descriptor containing this SID.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
    }
    // SAFETY: A successful conversion returns terminated LocalAlloc storage.
    let result = unsafe { text.to_string() };
    // SAFETY: Free the conversion result once, after copying it.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
    }
    Ok(result?)
}

/// Retains executable and ancestor handles, preventing path deletion/replacement
/// while startup and the broker lifetime still depend on this installation.
pub struct InstalledBinary {
    path: PathBuf,
    native_image: String,
    _objects: Vec<OwnedHandle>,
}

impl InstalledBinary {
    pub fn open(path: &Path) -> Result<Self> {
        ensure!(
            path.file_name().and_then(OsStr::to_str).is_some_and(|name| name.eq_ignore_ascii_case("anyremote-windows-input-broker.exe")),
            "installed input helper has an unexpected executable name"
        );
        ensure!(
            path.is_absolute()
                && !path
                    .components()
                    .any(|part| matches!(part, Component::ParentDir)),
            "installed helper requires an absolute normalized path"
        );
        local_fixed_volume(path)?;
        let mut objects = Vec::new();
        for (index, object) in path.ancestors().enumerate() {
            let text = wide(object)?;
            // SAFETY: Open existing metadata only, without following a leaf reparse
            // point or granting delete sharing; every ancestor is checked and retained.
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(text.as_ptr()),
                    READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    None,
                )?
            };
            // SAFETY: CreateFile transferred this owned filesystem handle.
            let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: This metadata query borrows the retained file/directory.
            unsafe {
                GetFileInformationByHandle(handle, &mut info)?;
            }
            ensure!(
                info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
                "installation contains a reparse point: {}",
                object.display()
            );
            ensure!(
                index != 0 || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0,
                "helper is not an executable file"
            );
            check_protected_acl(handle, index)
                .with_context(|| format!("unprotected installation: {}", object.display()))?;
            objects.push(owned);
        }
        let native_names = objects
            .iter()
            .map(|object| file_name(raw(object), VOLUME_NAME_NT))
            .collect::<Result<Vec<_>>>()?;
        // DOS mappings can change between individual opens. Retaining handles
        // alone is insufficient unless every handle belongs to this leaf's
        // original native path, including the volume root.
        validate_native_ancestors(&native_names)?;
        let native_image = native_names[0].clone();
        let path = PathBuf::from(file_name(raw(&objects[0]), VOLUME_NAME_DOS)?);
        let device = local_fixed_volume(&path)?;
        ensure!(
            native_image.starts_with(&format!("{device}\\")),
            "installation drive no longer resolves the retained executable volume"
        );
        Ok(Self {
            path,
            native_image,
            _objects: objects,
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn verify_process(&self, process: &Peer) -> Result<()> {
        ensure!(
            process.is_alive()?
                && process_matches_retained_file(
                    process.handle(),
                    raw(&self._objects[0]),
                    &self.native_image,
                )?,
            "launched helper is not the retained installed executable"
        );
        Ok(())
    }
}

fn check_protected_acl(handle: HANDLE, index: usize) -> Result<()> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Query the opened object's own descriptor, avoiding a path lookup race.
    unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()?;
    }
    let descriptor = Descriptor(descriptor);
    check_protected_descriptor(&descriptor, index)
}

fn check_protected_descriptor(descriptor: &Descriptor, index: usize) -> Result<()> {
    let leaf = index == 0;
    let mut owner = PSID::default();
    let mut dacl = std::ptr::null_mut();
    let (mut owner_defaulted, mut dacl_present, mut dacl_defaulted) =
        (BOOL::default(), BOOL::default(), BOOL::default());
    // SAFETY: Descriptor owns the complete native descriptor throughout each
    // query and the subsequent ACE walk; output pointers refer to local values.
    unsafe {
        GetSecurityDescriptorOwner(descriptor.0, &mut owner, &mut owner_defaulted)?;
        GetSecurityDescriptorDacl(
            descriptor.0,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )?;
    }
    // The Windows service SID is stable and identifies TrustedInstaller, not a user.
    const TRUSTED_INSTALLER: &str =
        "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
    let trusted =
        |sid: &str| matches!(sid, "S-1-5-18" | "S-1-5-32-544") || !leaf && sid == TRUSTED_INSTALLER;
    ensure!(trusted(&sid_text(owner)?), "untrusted installation owner");
    let (mut control, mut revision) = (0, 0);
    // SAFETY: Descriptor and output pointers remain valid for this query.
    unsafe {
        GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision)?;
    }
    ensure!(
        dacl_present.as_bool() && !dacl.is_null() && (!leaf || control & SE_DACL_PROTECTED.0 != 0),
        "missing protected non-null DACL"
    );
    // The executable directory must also reject file/subdirectory creation:
    // adjacent imports or loader redirection files can affect the next launch.
    // Higher ancestors may permit creating unrelated siblings, but never
    // deleting/replacing this already-retained branch or changing its security.
    let writes = if index <= 1 { 0x500d_0156 } else { 0x500d_0040 };
    // SAFETY: GetSecurityInfo returned the ACL within the retained descriptor.
    for index in 0..unsafe { (*dacl).AceCount } {
        let mut ace = std::ptr::null_mut();
        // SAFETY: Windows bounds-checks the index and returns an ACE in the descriptor.
        unsafe {
            GetAce(dacl, u32::from(index), &mut ace)?;
        }
        // SAFETY: All ACEs begin with an ACE_HEADER.
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        ensure!(
            matches!(header.AceType, 0 | 1),
            "unsupported installation ACE"
        );
        if header.AceType == 0 && header.AceFlags & 8 == 0 {
            // SAFETY: The checked type selects ACCESS_ALLOWED_ACE.
            let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
            if allowed.Mask & writes != 0 {
                ensure!(
                    trusted(&sid_text(PSID(
                        (&raw const allowed.SidStart).cast_mut().cast()
                    ))?),
                    "untrusted installation writer"
                );
            }
        }
    }
    Ok(())
}

pub(crate) struct Descriptor(pub PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: Descriptor constructors transfer a single LocalAlloc allocation.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(sddl: &str) -> Descriptor {
        let text = wide(sddl).unwrap();
        let mut value = PSECURITY_DESCRIPTOR::default();
        // SAFETY: The fixed test SDDL is terminated and conversion returns one
        // owned LocalAlloc descriptor. This does not change a Windows object.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(text.as_ptr()),
                SDDL_REVISION_1,
                &mut value,
                None,
            )
            .unwrap();
        }
        Descriptor(value)
    }

    #[test]
    fn executable_directory_rejects_adjacent_file_and_subdirectory_creation() {
        let safe = descriptor("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;BU)");
        for index in 0..=2 {
            check_protected_descriptor(&safe, index).unwrap();
        }
        for mask in [0x2, 0x4, 0x40, 0x10000, 0x40000, 0x80000, 0x40000000] {
            let writable = descriptor(&format!(
                "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x{mask:x};;;BU)"
            ));
            assert!(check_protected_descriptor(&writable, 0).is_err());
            assert!(check_protected_descriptor(&writable, 1).is_err());
            if mask == 0x2 || mask == 0x4 {
                // Creating unrelated siblings in higher standard ancestors
                // does not allow altering this existing protected branch.
                check_protected_descriptor(&writable, 2).unwrap();
            } else {
                assert!(check_protected_descriptor(&writable, 2).is_err());
            }
        }
        let untrusted_owner = descriptor("O:BUG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GRGX;;;BU)");
        assert!(check_protected_descriptor(&untrusted_owner, 1).is_err());
    }

    #[test]
    fn retained_ancestor_chain_rejects_dos_mapping_substitution() {
        let names = [
            r"\Device\HarddiskVolume3\Program Files\AnyRemote\helper.exe",
            r"\Device\HarddiskVolume3\Program Files\AnyRemote",
            r"\Device\HarddiskVolume3\Program Files",
            "\\Device\\HarddiskVolume3\\",
        ]
        .map(str::to_owned);
        validate_native_ancestors(&names).unwrap();
        for index in 1..names.len() {
            let mut changed = names.clone();
            changed[index] = changed[index].replace("Volume3", "Volume4");
            assert!(validate_native_ancestors(&changed).is_err());
        }
        let mut changed = names.clone();
        changed[1] = r"\Device\HarddiskVolume3\Program Files\AnyRemoteSibling".into();
        assert!(validate_native_ancestors(&changed).is_err());
        assert!(validate_native_ancestors(&names[..3]).is_err());
        let mut extra = names.to_vec();
        extra.push(r"\Device".into());
        assert!(validate_native_ancestors(&extra).is_err());
    }
    fn token(high: bool, authentication_id: u64) -> TokenIdentity {
        TokenIdentity {
            user_sid: "S-1-5-21-1-2-3-1000".into(),
            logon_sid: format!("S-1-5-5-0-{authentication_id}"),
            session_id: 1,
            authentication_id,
            integrity_rid: if high { 12288 } else { 8192 },
            elevation_type: if high { 2 } else { 3 },
            elevated: high,
            ui_access: false,
        }
    }
    #[test]
    fn linked_authentication_ids_are_distinct_not_overwritten() {
        let medium = token(false, 100);
        let high = token(true, 101);
        validate_pair(&medium, &high, &high, &medium).unwrap();
        let unrelated = token(false, 102);
        assert!(validate_pair(&unrelated, &high, &high, &medium).is_err());
    }
    #[test]
    fn same_sid_and_session_do_not_substitute_for_linked_token_proof() {
        let medium = token(false, 100);
        let high = token(true, 101);
        let other_high = token(true, 102);
        assert!(validate_pair(&medium, &high, &other_high, &medium).is_err());
    }
    #[test]
    fn rejects_uiaccess_system_and_unrelated_session() {
        let medium = token(false, 100);
        let high = token(true, 101);
        for changed in [
            TokenIdentity {
                ui_access: true,
                ..high.clone()
            },
            TokenIdentity {
                integrity_rid: 16384,
                ..high.clone()
            },
            TokenIdentity {
                session_id: 2,
                ..high.clone()
            },
        ] {
            assert!(validate_pair(&medium, &changed, &changed, &medium).is_err());
        }
    }

    #[test]
    fn native_medium_linked_identity_is_read_without_using_it_as_primary() {
        let process = Peer::current().unwrap();
        if process.token().elevation_type != TokenElevationTypeLimited.0 {
            // This test needs an existing split-token Medium test runner. It
            // never requests elevation or creates another process to obtain one.
            return;
        }
        require_medium(process.token()).unwrap();
        let linked = linked_token(raw(&process.token_handle)).unwrap();
        let native: TOKEN_STATISTICS = token_info(raw(&linked), TokenStatistics)
            .unwrap()
            .value()
            .unwrap();
        let identity = token_identity(raw(&linked), TokenSource::Linked).unwrap();
        require_high(&identity).unwrap();
        assert_eq!(identity.user_sid, process.token().user_sid);
        assert_eq!(identity.session_id, process.token().session_id);
        if native.TokenType == TokenImpersonation {
            assert!(token_identity(raw(&linked), TokenSource::Process).is_err());
        }
    }

    #[test]
    fn restricting_sid_and_appcontainer_scope_is_not_uac_filtering() {
        require_token_scope(false, 0).unwrap();
        assert!(require_token_scope(true, 0).is_err());
        assert!(require_token_scope(false, 1).is_err());
    }

    #[test]
    fn installation_root_rejects_unc_subst_and_unknown_devices() {
        assert_eq!(
            installation_drive(Path::new(r"C:\Program Files\AnyRemote\InputBroker")).unwrap(),
            b'C'
        );
        assert_eq!(
            installation_drive(Path::new(r"\\?\C:\Program Files\AnyRemote\InputBroker")).unwrap(),
            b'C'
        );
        for path in [
            r"\\server\share\broker.exe",
            r"\\?\UNC\server\share\broker.exe",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\broker.exe",
            r"C:relative.exe",
        ] {
            assert!(installation_drive(Path::new(path)).is_err());
        }
        assert!(direct_disk_device(r"\Device\HarddiskVolume3"));
        for target in [
            r"\??\C:\substitute",
            r"\Device\LanmanRedirector\server",
            r"\Device\HarddiskVolume3\alias",
            r"\Device\HarddiskVolumeShadowCopy1",
        ] {
            assert!(!direct_disk_device(target));
        }
    }

    #[test]
    fn native_process_image_matches_retained_file_without_dos_alias_comparison() {
        let process = Peer::current().unwrap();
        assert!(process_matches_file(process.handle(), &process.identity().image).unwrap());
        let image = open_image_file(&process.identity().image).unwrap();
        let native = file_name(raw(&image), VOLUME_NAME_NT).unwrap();
        eprintln!(
            "queried_native={:?}; retained_native={native:?}",
            process_image_name(process.handle(), PROCESS_NAME_NATIVE).unwrap()
        );
        let other = TemporaryFile::new();
        assert!(!process_matches_file(process.handle(), &other.path).unwrap());
        let other_handle = open_image_file(&other.path).unwrap();
        // Even a matching name cannot substitute another retained file identity.
        assert!(
            !process_matches_retained_file(process.handle(), raw(&other_handle), &native).unwrap()
        );
        assert!(process_matches_file(process.handle(), Path::new("relative.exe")).is_err());
    }

    struct TemporaryFile {
        path: PathBuf,
    }

    impl TemporaryFile {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "anyremote-peer-image-{}-{nonce}.bin",
                std::process::id()
            ));
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            Self { path }
        }
    }

    impl Drop for TemporaryFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[test]
    fn native_process_image_accepts_its_actual_short_path_launch() {
        use std::os::windows::process::CommandExt;
        let image = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let name = wide(&image).unwrap();
        let mut short = vec![0u16; 32768];
        // SAFETY: Both the terminated source path and writable destination cover
        // the declared lengths. This only queries an existing executable alias.
        let length = unsafe { GetShortPathNameW(PCWSTR(name.as_ptr()), Some(&mut short)) };
        assert!(length > 0 && (length as usize) < short.len());
        let short = PathBuf::from(String::from_utf16(&short[..length as usize]).unwrap());
        if short == image {
            eprintln!("8.3 launch subcase unavailable: this path has no short-name alias");
            return;
        }
        let module = module_path!().split_once("::").unwrap().1;
        let test = format!(
            "{module}::native_process_image_matches_retained_file_without_dos_alias_comparison"
        );
        let mut child = std::process::Command::new(&short)
            .args(["--exact", &test, "--nocapture"])
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // SAFETY: This is the original, still-retained handle of our own test
        // child. The bounded wait neither observes nor controls any other actor.
        let waited = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 10_000) };
        if waited != WAIT_OBJECT_0 {
            let _ = child.kill();
            let _ = child.wait();
            panic!("owned short-path test child did not finish: {waited:?}");
        }
        let output = child.wait_with_output().unwrap();
        eprintln!(
            "short_launch={short:?}; {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout)
                .contains("test result: ok. 1 passed; 0 failed;")
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("queried_native="));
    }

    #[test]
    fn canceling_native_wait_releases_runtime_shutdown() {
        let (send, receive) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            // SAFETY: This unnamed event has no GUI/input effects or external peer.
            let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()).unwrap() };
            // SAFETY: The successful creation transferred one owned event handle.
            let handle = Arc::new(unsafe { OwnedHandle::from_raw_handle(handle.0) });
            runtime.block_on(async {
                assert!(
                    !wait_handle(handle.clone(), Some(Duration::ZERO))
                        .await
                        .unwrap()
                );
                assert!(
                    tokio::time::timeout(
                        Duration::from_millis(10),
                        wait_handle(handle.clone(), None)
                    )
                    .await
                    .is_err()
                );
                // Keep the first event permanently nonsignaled: waking it here
                // would hide an orphaned blocking wait. Use another event for
                // the successful-notification assertion.
                // SAFETY: A second unnamed event has no GUI/input effects.
                let signaled = unsafe { CreateEventW(None, true, true, PCWSTR::null()).unwrap() };
                // SAFETY: The successful creation transferred one owned handle.
                let signaled = Arc::new(unsafe { OwnedHandle::from_raw_handle(signaled.0) });
                assert!(
                    wait_handle(signaled, Some(Duration::from_secs(1)))
                        .await
                        .unwrap()
                );
            });
            // This waits forever with an orphaned INFINITE spawn_blocking wait.
            drop(runtime);
            send.send(()).unwrap();
        });
        receive
            .recv_timeout(Duration::from_secs(3))
            .expect("canceled waiter held runtime shutdown");
        thread.join().unwrap();
    }
}
