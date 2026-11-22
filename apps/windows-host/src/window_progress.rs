//! Exact taskbar progress explicitly published by a cooperating source window.
//!
//! `ITaskbarList3` has no progress getter. Shell UIA percentages are grouped,
//! approximate and cannot distinguish Normal, Paused and Error. This endpoint
//! therefore never searches Shell buttons, parses titles or infers native state.
//! A missing/unstable cooperative reply is unavailable, not NoProgress.
//!
//! This is private application IPC, not a public Windows progress protocol.
//! The source reports its successful native submissions, not proof of the
//! current Shell group's presentation. No pointers cross the process boundary.
use anyhow::{Result, ensure};
use anyremote_windows_control::TrackedWindow;
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Foundation::{LPARAM, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};

mod publisher;
pub(crate) use publisher::Publisher;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    NoProgress,
    Indeterminate,
    Normal,
    Error,
    Paused,
}

impl State {
    fn flag(self) -> u32 {
        match self {
            Self::NoProgress => 0,
            Self::Indeterminate => 1,
            Self::Normal => 2,
            Self::Error => 4,
            Self::Paused => 8,
        }
    }

    fn from_flag(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::NoProgress),
            1 => Some(Self::Indeterminate),
            2 => Some(Self::Normal),
            4 => Some(Self::Error),
            8 => Some(Self::Paused),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Value {
    pub completed: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub state: State,
    /// Original API arguments, including total=0 or completed>total. They are
    /// not a normalized fraction, and 100/100 does not imply NoProgress.
    pub value: Option<Value>,
}

const MAGIC: u32 = 0x4152_5001;
const UNAVAILABLE: u32 = u32::MAX;
const READ_BUDGET: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
#[repr(usize)]
enum Field {
    Protocol,
    Revision,
    State,
    HasValue,
    CompletedLow,
    CompletedHigh,
    TotalLow,
    TotalHigh,
}

fn query_message() -> Result<u32> {
    // SAFETY: registers a fixed scalar-only private query, never a broadcast.
    let message = unsafe { RegisterWindowMessageW(w!("AnyRemote.TaskbarProgress.Query.v1")) };
    ensure!(message != 0, "register taskbar progress query");
    Ok(message)
}

/// Call from an independent worker which owns no UI and never attaches input
/// queues. The native actor must recheck its authority/catalog before using the
/// result. This function retains and validates the exact window lifetime both
/// before and after the read; no numeric HWND supplied by a client is admitted.
///
/// All scalar requests share one 500 ms deadline. Timeout, unsupported replies
/// and concurrent publication return None without a retry or stale cache.
pub(crate) fn read(target: &TrackedWindow) -> Result<Option<Snapshot>> {
    let deadline = Instant::now() + READ_BUDGET;
    target.validate()?;
    let hwnd = target.hwnd();
    // SAFETY: querying a lifetime-validated HWND; no messages or input yet.
    let source_thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    // SAFETY: reads only the caller's own thread identity.
    let current_thread = unsafe { GetCurrentThreadId() };
    // SendMessageTimeout ignores its deadline for a shared input queue. The
    // host's dedicated worker never attaches queues; reject the direct case too.
    ensure!(
        source_thread != 0 && source_thread != current_thread,
        "taskbar progress must be read off the source UI thread"
    );
    let message = query_message()?;
    let result = read_fields(|field| {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let timeout = u32::try_from(remaining.as_millis()).ok()?;
        if timeout == 0 {
            return None;
        }
        let mut word = 0usize;
        // SAFETY: scalar field/version only; the result pointer is local storage
        // owned by SendMessageTimeout, never delivered to the foreign process.
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd,
                message,
                WPARAM(field as usize),
                LPARAM(MAGIC as isize),
                SMTO_BLOCK | SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                timeout,
                Some(&mut word),
            )
        };
        if sent.0 == 0 || Instant::now() >= deadline {
            None
        } else {
            // LRESULT sign extension differs across source bitness. The private
            // protocol always transports only the low 32 bits of each word.
            Some(word as u32)
        }
    });
    target.validate()?;
    Ok(result)
}

fn read_fields(mut get: impl FnMut(Field) -> Option<u32>) -> Option<Snapshot> {
    if get(Field::Protocol)? != MAGIC {
        return None;
    }
    let revision = get(Field::Revision)?;
    if revision == 0 || revision & 1 != 0 {
        return None;
    }
    let state = State::from_flag(get(Field::State)?)?;
    let value = match get(Field::HasValue)? {
        0 => None,
        1 => {
            let completed = u64::from(get(Field::CompletedLow)?)
                | (u64::from(get(Field::CompletedHigh)?) << 32);
            let total =
                u64::from(get(Field::TotalLow)?) | (u64::from(get(Field::TotalHigh)?) << 32);
            Some(Value { completed, total })
        }
        _ => return None,
    };
    if get(Field::Revision)? != revision
        || (matches!(state, State::NoProgress | State::Indeterminate) && value.is_some())
    {
        return None;
    }
    Some(Snapshot { state, value })
}

#[cfg(test)]
mod tests;
