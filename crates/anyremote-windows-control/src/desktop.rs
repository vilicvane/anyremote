//! Input checks are independent of target lifetime, so closed windows can clean up.
use crate::Error;
use windows::{
    Win32::{
        Foundation::HANDLE,
        System::{RemoteDesktop::*, StationsAndDesktops::*, Threading::*},
    },
    core::PWSTR,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Desktop {
    session: u32,
    station: String,
    name: String,
}

fn object_name(handle: HANDLE) -> Result<String, Error> {
    let mut bytes = 0;
    // SAFETY: A size-only query writes only the supplied length.
    unsafe {
        let _ = GetUserObjectInformationW(handle, UOI_NAME, None, 0, Some(&mut bytes));
    }
    if bytes == 0 || bytes > 65536 || bytes % 2 != 0 {
        return Err(Error::WrongDesktop);
    }
    let mut text = vec![0u16; bytes as usize / 2];
    // SAFETY: The aligned UTF-16 buffer has exactly the queried byte capacity.
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(text.as_mut_ptr().cast()),
            bytes,
            None,
        )
    }
    .map_err(|e| Error::native("GetUserObjectInformationW", e))?;
    let end = text
        .iter()
        .position(|&ch| ch == 0)
        .ok_or(Error::WrongDesktop)?;
    String::from_utf16(&text[..end]).map_err(|_| Error::WrongDesktop)
}

impl Desktop {
    pub(crate) fn current() -> Result<Self, Error> {
        let value = Self::observe()?;
        // Input into security desktops is deliberately outside this library's contract.
        if !value.station.eq_ignore_ascii_case("WinSta0")
            || !value.name.eq_ignore_ascii_case("Default")
        {
            return Err(Error::WrongDesktop);
        }
        Ok(value)
    }

    pub(crate) fn observe() -> Result<Self, Error> {
        let mut session = 0;
        // SAFETY: Queries for the calling process/thread, with valid output storage.
        let (station, desktop) = unsafe {
            ProcessIdToSessionId(GetCurrentProcessId(), &mut session)
                .map_err(|e| Error::native("ProcessIdToSessionId", e))?;
            (
                GetProcessWindowStation()
                    .map_err(|e| Error::native("GetProcessWindowStation", e))?,
                GetThreadDesktop(GetCurrentThreadId())
                    .map_err(|e| Error::native("GetThreadDesktop", e))?,
            )
        };
        Ok(Self {
            session,
            station: object_name(HANDLE(station.0))?,
            name: object_name(HANDLE(desktop.0))?,
        })
    }

    pub(crate) fn ensure_active(&self) -> Result<(), Error> {
        if &Self::current()? != self {
            return Err(Error::WrongDesktop);
        }
        // SAFETY: Read-only access to the current input desktop; closed below.
        let input =
            unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
                .map_err(|e| Error::native("OpenInputDesktop", e))?;
        let name = object_name(HANDLE(input.0));
        // SAFETY: This function owns the OpenInputDesktop result.
        unsafe {
            let _ = CloseDesktop(input);
        }
        if name? != self.name {
            return Err(Error::WrongDesktop);
        }
        let mut buffer = PWSTR::null();
        let mut bytes = 0;
        // SAFETY: WTS allocates the returned buffer; pointers remain valid until freed below.
        unsafe {
            WTSQuerySessionInformationW(
                None,
                self.session,
                WTSSessionInfoEx,
                &mut buffer,
                &mut bytes,
            )
        }
        .map_err(|e| Error::native("WTSQuerySessionInformationW", e))?;
        let valid = if !buffer.is_null() && bytes as usize >= size_of::<WTSINFOEXW>() {
            // SAFETY: WTSInfoEx query returned sufficient native structure bytes.
            let info = unsafe { buffer.0.cast::<WTSINFOEXW>().read_unaligned() };
            // SAFETY: Level 1 selects this union member, checked before reading it.
            info.Level == 1
                && unsafe {
                    let state = info.Data.WTSInfoExLevel1;
                    state.SessionId == self.session
                        && state.SessionState == WTSActive
                        && state.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
                }
        } else {
            false
        };
        // SAFETY: Buffer came from the WTS allocator (a null value is harmless).
        unsafe {
            WTSFreeMemory(buffer.0.cast());
        }
        if valid {
            Ok(())
        } else {
            Err(Error::WrongDesktop)
        }
    }
}
