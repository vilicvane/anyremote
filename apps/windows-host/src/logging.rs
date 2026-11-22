//! File output for an interactive agent launched without inherited handles.
use anyhow::Result;
use std::{fs::File, os::windows::io::AsRawHandle, path::Path};
use windows::Win32::{
    Foundation::HANDLE,
    System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
};

/// Diagnostics must not turn a successful operation or cleanup into an actor
/// panic when the launching process closes its stderr pipe. Protocol stdout and
/// the operation's own Result remain independent of this best-effort output.
macro_rules! diagnostic {
    ($($args:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr().lock(), $($args)*);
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
        Ok(Self {
            _stdout: stdout,
            _stderr: stderr,
        })
    }
}
