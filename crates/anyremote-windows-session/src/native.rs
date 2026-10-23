use crate::{Error, SessionIdentity, SessionSnapshot};
use std::{
    ffi::OsStr,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, LookupAccountNameW, PSID,
            SID_NAME_USE, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER,
            TokenSessionId, TokenStatistics, TokenUser,
        },
        System::{
            RemoteDesktop::WTSQueryUserToken,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{PCWSTR, PWSTR},
};

pub(crate) fn handle(owned: &OwnedHandle) -> HANDLE {
    HANDLE(owned.as_raw_handle())
}

pub(crate) fn own(handle: HANDLE) -> OwnedHandle {
    // SAFETY: All callers pass a newly returned owned, valid Win32 handle exactly once.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

pub(crate) fn wide(value: &OsStr) -> Result<Vec<u16>, Error> {
    let mut value: Vec<_> = value.encode_wide().collect();
    if value.contains(&0) {
        return Err(Error::InvalidArgument("strings must not contain NUL"));
    }
    value.push(0);
    Ok(value)
}

pub(crate) fn current_token() -> Result<OwnedHandle, Error> {
    let mut token = HANDLE::default();
    // SAFETY: Current process pseudo-handle is valid and token is writable.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|e| Error::native("open current process token", e))?;
    Ok(own(token))
}

pub(crate) fn session_token(id: u32) -> Result<OwnedHandle, Error> {
    let mut token = HANDLE::default();
    // SAFETY: token is writable; the API validates the session and caller's privileges.
    unsafe { WTSQueryUserToken(id, &mut token) }
        .map_err(|e| Error::native("query session user token (LocalSystem/SeTcb required)", e))?;
    Ok(own(token))
}

pub(crate) fn token_info(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
) -> Result<Vec<usize>, Error> {
    let mut size = 0;
    // SAFETY: Null-buffer probe writes only the required byte count.
    let probe = unsafe { GetTokenInformation(token, class, None, 0, &mut size) };
    if size == 0 {
        return Err(probe
            .err()
            .map_or(Error::InvalidData("empty token information"), |e| {
                Error::native("size token information", e)
            }));
    }
    let mut buffer = vec![0_usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: usize storage is sufficiently aligned for these token structures;
    // its initialized allocation covers size bytes and remains owned by the caller.
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )
    }
    .map_err(|e| Error::native("read token information", e))?;
    Ok(buffer)
}

pub(crate) fn identity(
    token: HANDLE,
    snapshot: &SessionSnapshot,
) -> Result<SessionIdentity, Error> {
    let session = token_info(token, TokenSessionId)?;
    if session.len() * size_of::<usize>() < size_of::<u32>() {
        return Err(Error::InvalidData("undersized token session"));
    }
    // SAFETY: The typed token class returned at least a u32.
    let session_id = unsafe { session.as_ptr().cast::<u32>().read() };
    if session_id != snapshot.session_id || snapshot.logon_time_100ns <= 0 {
        return Err(Error::StaleSession);
    }
    let stats = token_info(token, TokenStatistics)?;
    let user = token_info(token, TokenUser)?;
    if stats.len() * size_of::<usize>() < size_of::<TOKEN_STATISTICS>()
        || user.len() * size_of::<usize>() < size_of::<TOKEN_USER>()
    {
        return Err(Error::InvalidData("undersized token identity"));
    }
    // SAFETY: Each buffer is aligned, correctly sized and returned for this exact class.
    let stats = unsafe { stats.as_ptr().cast::<TOKEN_STATISTICS>().read() };
    // SAFETY: The SID pointer refers to the still-retained user buffer.
    let user_info = unsafe { user.as_ptr().cast::<TOKEN_USER>().read() };
    let user_sid = sid_string(user_info.User.Sid)?;
    Ok(SessionIdentity {
        session_id,
        user_sid,
        authentication_id: ((stats.AuthenticationId.HighPart as u32 as u64) << 32)
            | u64::from(stats.AuthenticationId.LowPart),
        logon_time_100ns: snapshot.logon_time_100ns,
    })
}

pub(crate) fn sid_string(value: PSID) -> Result<String, Error> {
    let mut sid = PWSTR::null();
    // SAFETY: The token-owned SID remains valid and sid receives an allocated string.
    unsafe { ConvertSidToStringSidW(value, &mut sid) }
        .map_err(|e| Error::native("format user SID", e))?;
    // SAFETY: Successful conversion returns an allocated terminated UTF-16 SID string.
    let result = unsafe { sid.to_string() }.map_err(|_| Error::InvalidData("invalid SID string"));
    // SAFETY: ConvertSidToStringSidW transfers this allocation for LocalFree.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
    }
    result
}

pub(crate) fn account_sid(account: &str) -> Result<String, Error> {
    let account = wide(OsStr::new(account))?;
    let (mut sid_bytes, mut domain_chars, mut kind) = (0, 0, SID_NAME_USE::default());
    // SAFETY: Sizing call provides no buffers; only sizes/kind are written.
    let probe = unsafe {
        LookupAccountNameW(
            None,
            PCWSTR(account.as_ptr()),
            None,
            &mut sid_bytes,
            None,
            &mut domain_chars,
            &mut kind,
        )
    };
    if sid_bytes == 0 || sid_bytes > 65_536 || domain_chars > 65_536 {
        return Err(probe
            .err()
            .map_or(Error::InvalidData("invalid account SID size"), |e| {
                Error::native("resolve session account SID size", e)
            }));
    }
    let mut sid = vec![0_usize; (sid_bytes as usize).div_ceil(size_of::<usize>())];
    let mut domain = vec![0_u16; domain_chars.max(1) as usize];
    // SAFETY: Aligned SID buffer and UTF-16 domain buffer cover the returned sizes.
    unsafe {
        LookupAccountNameW(
            None,
            PCWSTR(account.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_bytes,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_chars,
            &mut kind,
        )
    }
    .map_err(|e| Error::native("resolve session account SID", e))?;
    sid_string(PSID(sid.as_mut_ptr().cast()))
}
