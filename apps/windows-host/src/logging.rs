//! File output for an interactive agent launched without inherited handles.
use anyhow::Result;
use std::{
    fs::File,
    io::{self, ErrorKind, StderrLock},
    os::windows::io::AsRawHandle,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use windows::Win32::{
    Foundation::HANDLE,
    System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
};

static PIPE_CLOSED: AtomicBool = AtomicBool::new(false);

/// Both formatted Host diagnostics and raw media lines use the same sink.
/// Once its reader closes, further writes cannot succeed on that pipe.
pub(crate) fn write_diagnostic(write: impl FnOnce(&mut StderrLock<'_>) -> io::Result<()>) {
    if !PIPE_CLOSED.load(Ordering::Relaxed)
        && let Err(error) = write(&mut io::stderr().lock())
        && error.kind() == ErrorKind::BrokenPipe
    {
        PIPE_CLOSED.store(true, Ordering::Relaxed);
    }
}

macro_rules! diagnostic {
    ($($args:tt)*) => {{
        use ::std::io::Write as _;
        $crate::logging::write_diagnostic(|sink| ::std::writeln!(sink, $($args)*));
    }};
}
pub(crate) use diagnostic;

pub(crate) struct Logs {
    _stdout: File,
    _stderr: File,
}

impl Logs {
    pub fn open(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let stdout = File::create_new(directory.join("host.stdout.jsonl"))?;
        let stderr = File::create_new(directory.join("host.stderr.log"))?;
        // SAFETY: files remain owned for the entire agent lifetime, including
        // native-thread teardown. No handles are inherited by APPs or workers.
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, HANDLE(stdout.as_raw_handle()))?;
            SetStdHandle(STD_ERROR_HANDLE, HANDLE(stderr.as_raw_handle()))?;
        }
        PIPE_CLOSED.store(false, Ordering::Relaxed);
        Ok(Self {
            _stdout: stdout,
            _stderr: stderr,
        })
    }
}
