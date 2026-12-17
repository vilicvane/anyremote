//! Identity of the OS capture receiver; never an independent input grant.
//!
//! The caller must separately prove this press's source drag lifecycle and
//! in-source destination. This module sends no window messages or input.
//! System-directory trust is the ordinary Windows trust boundary; identifying
//! the original image file does not attest arbitrary in-memory code injection.
use crate::{
    Error,
    input::capture::PointerOrigin,
    window::{Desktop, OwnedHandle},
};
use std::{mem::size_of, sync::Arc};
use windows::{
    Win32::{
        Foundation::{CompareObjectHandles, HANDLE, HWND, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Security::{
            GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenSessionId, TokenStatistics,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_TYPE_DISK, FileIdInfo, GetFileInformationByHandleEx, GetFileType,
            GetFinalPathNameByHandleW, OPEN_EXISTING, VOLUME_NAME_NT,
        },
        System::{
            StationsAndDesktops::GetThreadDesktop,
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                GetProcessIdOfThread, OpenProcess, OpenProcessToken, OpenThread,
                PROCESS_NAME_NATIVE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                QueryFullProcessImageNameW, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SYNCHRONIZE,
                WaitForSingleObject,
            },
        },
        UI::WindowsAndMessaging::{
            GUITHREADINFO, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
            GetWindowThreadProcessId,
        },
    },
    core::{PCWSTR, PWSTR},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiverKind {
    OutOfProcessBroker,
    InThreadOle,
}

pub(super) struct Receiver {
    origin: PointerOrigin,
    hwnd: HWND,
    process: OwnedHandle,
    thread: OwnedHandle,
    desktop: Arc<Desktop>,
    pid: u32,
    tid: u32,
    kind: ReceiverKind,
    // Pin the original system file against write/replacement for the lease.
    // The retained process cannot be confused with a reused numeric PID.
    _image: Option<OwnedHandle>,
}

impl Receiver {
    pub(super) fn into_cleanup_queue(self) -> CleanupQueue {
        CleanupQueue::new(self.thread, self.tid)
    }

    pub(super) fn bind(origin: &PointerOrigin, capture: HWND) -> Result<Self, Error> {
        queues(origin, capture, receiver_class(capture))?;
        let (pid, tid) = window_identity(capture)?;
        let process = open_process(pid)?;
        let thread = open_thread(tid)?;
        // SAFETY: The live query handle identifies the thread's original process.
        if unsafe { GetProcessIdOfThread(thread.0) } != pid {
            return Err(Error::StaleTarget);
        }
        let hit = origin.validate_hit()?;
        let (source_pid, source_tid) = window_identity(hit)?;
        let source = open_process(source_pid)?;
        if process_scope(source.0)? != process_scope(process.0)? {
            return Err(Error::InvalidTarget(
                "system drag receiver has another logon/session",
            ));
        }
        // SAFETY: Both handles are live owned kernel process handles opened above.
        let same_source_process = unsafe { CompareObjectHandles(process.0, source.0) }.as_bool();
        let (kind, image) = if (pid, tid) == (source_pid, source_tid)
            && tid == origin.thread_id()
            && same_source_process
            && ole_clipboard_class(capture)
        {
            (ReceiverKind::InThreadOle, None)
        } else {
            let image = system_image()?;
            if !matches_image(process.0, image.0)? {
                return Err(Error::InvalidTarget(
                    "capture is not the original system drag image",
                ));
            }
            (ReceiverKind::OutOfProcessBroker, Some(image))
        };
        let (_, _, desktop) = origin.window().pointer_origin_identity()?;
        same_desktop(&thread, tid, &desktop)?;
        // Do not install a marker or send a message to the system window.
        // Process/thread handles exclude numeric PID/TID reuse; the separately
        // armed witness must exclude capture end/replacement in this press.
        let receiver = Self {
            origin: origin.clone(),
            hwnd: capture,
            process,
            thread,
            desktop,
            pid,
            tid,
            kind,
            _image: image,
        };
        receiver.validate()?;
        Ok(receiver)
    }

    pub(super) fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    pub(super) fn visual_thread(&self, tid: u32) -> Result<OwnedHandle, Error> {
        let thread = open_thread(tid)?;
        self.check_visual_thread(&thread, tid)?;
        Ok(thread)
    }

    pub(super) fn check_visual_thread(&self, thread: &OwnedHandle, tid: u32) -> Result<(), Error> {
        // SAFETY: Querying through the retained thread handle also excludes TID reuse.
        if unsafe { GetProcessIdOfThread(thread.0) } != self.pid {
            return Err(Error::StaleTarget);
        }
        same_desktop(thread, tid, &self.desktop)
    }

    pub(super) fn validate(&self) -> Result<(), Error> {
        alive(self.process.0)?;
        same_desktop(&self.thread, self.tid, &self.desktop)?;
        if window_identity(self.hwnd())? != (self.pid, self.tid) {
            return Err(Error::StaleTarget);
        }
        let valid_class = match self.kind {
            ReceiverKind::OutOfProcessBroker => receiver_class(self.hwnd()),
            ReceiverKind::InThreadOle => {
                self.tid == self.origin.thread_id() && ole_clipboard_class(self.hwnd())
            }
        };
        if !valid_class {
            return Err(Error::InvalidTarget(
                "unexpected system drag receiver window",
            ));
        }
        queues(
            &self.origin,
            self.hwnd(),
            self.kind == ReceiverKind::OutOfProcessBroker,
        )?;
        if window_identity(self.hwnd())? != (self.pid, self.tid) {
            return Err(Error::StaleTarget);
        }
        alive(self.process.0)?;
        alive(self.thread.0)
    }
}

/// Retains the receiver's original kernel thread. This observation can veto
/// cleanup even if foreground and source are now attached to other queues.
pub(super) struct CleanupQueue {
    thread: OwnedHandle,
    tid: u32,
}

impl CleanupQueue {
    pub(super) fn new(thread: OwnedHandle, tid: u32) -> Self {
        Self { thread, tid }
    }

    pub(super) fn ensure_idle(&self) -> Result<(), Error> {
        // SAFETY: The retained handle has SYNCHRONIZE access. A dead thread
        // cannot capture; its numeric ID must never attest a replacement.
        match unsafe { WaitForSingleObject(self.thread.0, 0) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT if gui(self.tid)?.hwndCapture.0.is_null() => Ok(()),
            WAIT_TIMEOUT => Err(Error::CleanupPending),
            _ => Err(Error::native(
                "observe retiring drag thread",
                windows::core::Error::from_thread(),
            )),
        }
    }
}

pub(super) fn receiver_class(hwnd: HWND) -> bool {
    let mut class = [0u16; 32];
    // SAFETY: Read-only class query with a bounded writable buffer.
    let length = unsafe { GetClassNameW(hwnd, &mut class) };
    length > 0
        && class[..length as usize]
            .iter()
            .copied()
            .eq("DragWindow".encode_utf16())
}

pub(super) fn ole_clipboard_class(hwnd: HWND) -> bool {
    let mut class = [0u16; 32];
    // SAFETY: Read-only class query with a bounded writable buffer.
    let length = unsafe { GetClassNameW(hwnd, &mut class) };
    length > 0
        && class[..length as usize]
            .iter()
            .copied()
            .eq("CLIPBRDWNDCLASS".encode_utf16())
}

fn open_thread(tid: u32) -> Result<OwnedHandle, Error> {
    // SAFETY: Retain only query/synchronize rights for the observed thread.
    unsafe {
        OpenThread(
            THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE,
            false,
            tid,
        )
    }
    .map(OwnedHandle)
    .map_err(|e| Error::native("retain system drag thread", e))
}

fn window_identity(hwnd: HWND) -> Result<(u32, u32), Error> {
    let mut pid = 0;
    // SAFETY: Native identity query tolerates destroyed/null handles.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || tid == 0 {
        return Err(Error::StaleTarget);
    }
    Ok((pid, tid))
}

fn gui(tid: u32) -> Result<GUITHREADINFO, Error> {
    let mut value = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Valid sized output; zero requests the current foreground queue.
    unsafe { GetGUIThreadInfo(tid, &mut value) }
        .map_err(|e| Error::native("read system drag capture queue", e))?;
    Ok(value)
}

fn queues(origin: &PointerOrigin, capture: HWND, allow_detached_broker: bool) -> Result<(), Error> {
    origin.validate_hit()?;
    let root = origin.window().hwnd();
    // SAFETY: Foreground queries neither activate nor message a window.
    let before = unsafe { GetForegroundWindow() };
    let source = gui(origin.thread_id())?;
    let foreground = gui(0)?;
    let broker = if allow_detached_broker {
        let (_, tid) = window_identity(capture)?;
        Some(gui(tid)?)
    } else {
        None
    };
    // SAFETY: Recheck after the GUI observations to reject focus handoff.
    let after = unsafe { GetForegroundWindow() };
    if before != root || after != root {
        return Err(Error::NotForeground);
    }
    let matched = queue_matches(root, capture, &source, &foreground)
        || broker.as_ref().is_some_and(|broker| {
            detached_broker_queue_matches(root, capture, &source, &foreground, broker)
        });
    if !matched {
        return Err(Error::StateChanged);
    }
    origin.validate_hit()?;
    Ok(())
}

fn queue_matches(
    root: HWND,
    capture: HWND,
    source: &GUITHREADINFO,
    foreground: &GUITHREADINFO,
) -> bool {
    !root.0.is_null()
        && !capture.0.is_null()
        && root != capture
        && source.hwndActive == root
        && foreground.hwndActive == root
        && source.hwndCapture == capture
        && foreground.hwndCapture == capture
}

fn detached_broker_queue_matches(
    root: HWND,
    capture: HWND,
    source: &GUITHREADINFO,
    foreground: &GUITHREADINFO,
    broker: &GUITHREADINFO,
) -> bool {
    !root.0.is_null()
        && !capture.0.is_null()
        && root != capture
        && source.hwndActive == root
        && foreground.hwndActive == root
        && source.hwndCapture.0.is_null()
        && foreground.hwndCapture.0.is_null()
        && broker.hwndCapture == capture
}

fn alive(handle: HANDLE) -> Result<(), Error> {
    // SAFETY: Every caller retains the original synchronize-capable object.
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_TIMEOUT => Ok(()),
        WAIT_OBJECT_0 => Err(Error::StaleTarget),
        _ => Err(Error::native(
            "query system drag object lifetime",
            windows::core::Error::from_thread(),
        )),
    }
}

fn same_desktop(thread: &OwnedHandle, tid: u32, desktop: &Desktop) -> Result<(), Error> {
    alive(thread.0)?;
    // SAFETY: The retained live thread supplies a borrowed desktop handle.
    let actual = unsafe { GetThreadDesktop(tid) }
        .map_err(|e| Error::native("read system drag receiver desktop", e))?;
    alive(thread.0)?;
    // SAFETY: Compare kernel objects, not desktop names or numeric handles.
    if !unsafe { CompareObjectHandles(HANDLE(actual.0), HANDLE(desktop.0.0)) }.as_bool() {
        return Err(Error::WrongDesktop);
    }
    Ok(())
}

fn open_process(pid: u32) -> Result<OwnedHandle, Error> {
    // SAFETY: Only read/wait access; the caller rechecks the native HWND binding.
    unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    }
    .map(OwnedHandle)
    .map_err(|e| Error::native("retain system drag process", e))
}

#[derive(Debug, PartialEq, Eq)]
struct ProcessScope {
    session: u32,
    logon: (u32, i32),
}

fn process_scope(process: HANDLE) -> Result<ProcessScope, Error> {
    let mut raw = HANDLE::default();
    // SAFETY: The process has query access and raw receives one owned token.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) }
        .map_err(|e| Error::native("open system drag process token", e))?;
    let token = OwnedHandle(raw);
    let mut stats = TOKEN_STATISTICS::default();
    let mut session = 0u32;
    let mut length = 0;
    // SAFETY: Both information classes have these fixed native layouts. No
    // returned pointers or variable-sized token buffers are dereferenced.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenStatistics,
            Some((&raw mut stats).cast()),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut length,
        )
        .map_err(|e| Error::native("read system drag logon", e))?;
        GetTokenInformation(
            token.0,
            TokenSessionId,
            Some((&raw mut session).cast()),
            size_of::<u32>() as u32,
            &mut length,
        )
        .map_err(|e| Error::native("read system drag session", e))?;
    }
    alive(process)?;
    Ok(ProcessScope {
        session,
        logon: (
            stats.AuthenticationId.LowPart,
            stats.AuthenticationId.HighPart,
        ),
    })
}

fn system_image() -> Result<OwnedHandle, Error> {
    let mut path = vec![0u16; 32768];
    // SAFETY: Bounded writable buffer; path comes from Windows, not an environment variable.
    let n = unsafe { GetSystemDirectoryW(Some(&mut path)) } as usize;
    if n == 0 || n >= path.len() {
        return Err(Error::native(
            "read Windows system directory",
            windows::core::Error::from_thread(),
        ));
    }
    path.truncate(n);
    path.extend("\\DataExchangeHost.exe".encode_utf16());
    path.push(0);
    image_file(&path)
}

fn image_file(path: &[u16]) -> Result<OwnedHandle, Error> {
    // SAFETY: All callers supply a NUL-terminated path. No write/delete sharing
    // allows replacement of the pinned image while this receiver exists.
    let file = OwnedHandle(
        unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|e| Error::native("pin system drag executable", e))?,
    );
    // SAFETY: Read-only query of the owned file handle.
    if unsafe { GetFileType(file.0) } != FILE_TYPE_DISK {
        return Err(Error::InvalidTarget("system drag image is not a disk file"));
    }
    Ok(file)
}

fn matches_image(process: HANDLE, expected: HANDLE) -> Result<bool, Error> {
    let expected = image_identity(expected)?;
    let mut name = vec![0u16; 32768];
    let mut length = name.len() as u32;
    // SAFETY: Retained query-capable process, bounded native UTF-16 output.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_NATIVE,
            PWSTR(name.as_mut_ptr()),
            &mut length,
        )
    }
    .map_err(|e| Error::native("read native system drag process image", e))?;
    let native = String::from_utf16(&name[..length as usize])
        .map_err(|_| Error::InvalidTarget("invalid native process image name"))?;
    if !native.starts_with(r"\Device\") {
        return Err(Error::InvalidTarget("unsupported native image namespace"));
    }
    // Reject unrelated (including remote) image paths before opening anything
    // named by that process. This narrowly supports the original canonical OS
    // executable, not arbitrary aliases/launchers. A name alone is not proof:
    // the opened native file must still have the pinned volume/file identity.
    if !native.eq_ignore_ascii_case(&expected.name) {
        return Ok(false);
    }
    let path: Vec<_> = format!(r"\\?\GLOBALROOT{native}")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let actual = image_file(&path)?;
    let same = expected.matches(&image_identity(actual.0)?);
    alive(process)?;
    Ok(same)
}

#[derive(Debug, PartialEq, Eq)]
struct ImageIdentity {
    name: String,
    volume: u64,
    id: [u8; 16],
}

impl ImageIdentity {
    fn matches(&self, other: &Self) -> bool {
        self.name.eq_ignore_ascii_case(&other.name)
            && self.volume == other.volume
            && self.id == other.id
    }
}

fn image_identity(file: HANDLE) -> Result<ImageIdentity, Error> {
    let mut identity = FILE_ID_INFO::default();
    // SAFETY: The metadata file handle and fixed-sized output are valid.
    unsafe {
        GetFileInformationByHandleEx(
            file,
            FileIdInfo,
            (&raw mut identity).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|e| Error::native("read system drag image file identity", e))?;
    let mut name = vec![0u16; 32768];
    // SAFETY: Native normalized filename into the bounded UTF-16 buffer.
    let length = unsafe { GetFinalPathNameByHandleW(file, &mut name, VOLUME_NAME_NT) } as usize;
    if length == 0 || length >= name.len() {
        return Err(Error::native(
            "resolve system drag image filename",
            windows::core::Error::from_thread(),
        ));
    }
    name.truncate(length);
    let name = String::from_utf16(&name)
        .map_err(|_| Error::InvalidTarget("invalid normalized image name"))?;
    Ok(ImageIdentity {
        name,
        volume: identity.VolumeSerialNumber,
        id: identity.FileId.Identifier,
    })
}

#[cfg(test)]
#[path = "receiver_tests.rs"]
mod tests;
