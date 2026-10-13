//! Linux-only tmux attachment. All asynchronous methods use the caller's Tokio
//! runtime with I/O and process support enabled. No runtime or polling is started.

use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    path::PathBuf,
    process::Stdio,
};

use nix::{
    fcntl::{FcntlArg, FdFlag, OFlag, fcntl},
    libc,
    pty::{Winsize, openpty},
};
use tokio::{io::unix::AsyncFd, process::Child};

pub mod control;

/// A nonempty, bounded tmux socket or session name.
///
/// Only ASCII letters, digits, `-` and `_` are accepted; the first character
/// must be alphanumeric. This excludes tmux target syntax and socket paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name(String);

impl Name {
    /// Validates a name of at most 64 bytes.
    pub fn new(value: impl Into<String>) -> io::Result<Self> {
        let value = value.into();
        if value.len() > 64
            || !value
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid tmux name",
            ));
        }
        Ok(Self(value))
    }

    /// Returns the validated name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Terminal dimensions in character cells; both dimensions are nonzero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    columns: u16,
    rows: u16,
}

impl Size {
    /// Validates dimensions before creating or resizing a PTY.
    pub fn new(columns: u16, rows: u16) -> io::Result<Self> {
        if columns == 0 || rows == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zero terminal dimension",
            ));
        }
        Ok(Self { columns, rows })
    }

    /// Width in character cells.
    pub fn columns(self) -> u16 {
        self.columns
    }

    /// Height in character cells.
    pub fn rows(self) -> u16 {
        self.rows
    }

    fn winsize(self) -> Winsize {
        Winsize {
            ws_row: self.rows,
            ws_col: self.columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

/// A private tmux server namespace running as the calling Unix user.
///
/// `tmux` must be installed and discoverable in `PATH`. This library does not
/// alter global configuration. A newly started server uses `/dev/null` as its
/// configuration; an existing server keeps its configuration. Authentication,
/// attachment ownership and shutdown policy belong to the caller.
#[derive(Clone, Debug)]
pub struct Tmux {
    socket: Name,
    configuration: PathBuf,
}

impl Tmux {
    /// Chooses the tmux socket namespace (`tmux -L <name>`).
    pub fn new(socket: Name) -> Self {
        Self {
            socket,
            configuration: "/dev/null".into(),
        }
    }

    /// Chooses a configuration file for newly created tmux servers. Existing
    /// servers retain their configuration. The file is read by tmux, not this
    /// library, and therefore must remain present until startup completes.
    pub fn with_configuration(mut self, path: impl Into<PathBuf>) -> Self {
        self.configuration = path.into();
        self
    }

    /// Attaches to a named session, creating it with the user's default shell
    /// when absent. Existing shells and terminal state are preserved.
    ///
    /// The returned PTY speaks `xterm-256color`; the caller must provide a
    /// compatible terminal. Startup errors produced by tmux appear on that PTY.
    /// Multiple local tmux clients remain possible; tmux's window-size policy
    /// determines their shared dimensions.
    pub fn attach(&self, session: &Name, size: Size) -> io::Result<Attachment> {
        let pair = openpty(Some(&size.winsize()), None)?;
        fcntl(&pair.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&pair.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&pair.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        let pty = Pty {
            fd: AsyncFd::new(pair.master)?,
        };
        let mut command = tokio::process::Command::new("tmux");
        command
            .args(["-L", self.socket.as_str(), "-f"])
            .arg(&self.configuration)
            .args(["new-session", "-A", "-s", session.as_str()])
            .env("TERM", "xterm-256color")
            .env_remove("TMUX")
            .stdin(Stdio::from(pair.slave.try_clone()?))
            .stdout(Stdio::from(pair.slave.try_clone()?))
            .stderr(Stdio::from(pair.slave))
            .kill_on_drop(true);
        // SAFETY: after fork, only async-signal-safe libc calls are made. The
        // command has installed the owned slave as fd 0 before this callback.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Attachment {
            pty,
            child: command.spawn()?,
        })
    }
}

/// An event-driven PTY. Reading and writing may run concurrently, but the
/// caller must serialize readers and serialize writers to preserve byte order.
pub struct Pty {
    fd: AsyncFd<OwnedFd>,
}

impl Pty {
    /// Reads terminal bytes. Cancellation before completion consumes no bytes.
    /// Returns zero when the slave closes (Linux reports this as `EIO`).
    pub async fn read(&self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            let mut ready = self.fd.readable().await?;
            let result =
                ready.try_io(|fd| nix::unistd::read(fd.get_ref(), output).map_err(io::Error::from));
            match result {
                Ok(Err(e)) if e.raw_os_error() == Some(libc::EIO) => return Ok(0),
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(result) => return result,
                Err(_) => continue,
            }
        }
    }

    /// Writes input with kernel backpressure. Cancellation can leave a prefix
    /// written; callers must not blindly replay the input after disconnection.
    pub async fn write_all(&self, mut input: &[u8]) -> io::Result<()> {
        while !input.is_empty() {
            let mut ready = self.fd.writable().await?;
            match ready
                .try_io(|fd| nix::unistd::write(fd.get_ref(), input).map_err(io::Error::from))
            {
                Ok(Ok(0)) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(Ok(count)) => input = &input[count..],
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(e)) => return Err(e),
                Err(_) => continue,
            }
        }
        Ok(())
    }

    /// Applies dimensions immediately; the kernel notifies the foreground
    /// process group with `SIGWINCH`. No timer or synthetic input is required.
    pub fn resize(&self, size: Size) -> io::Result<()> {
        let size = size.winsize();
        // SAFETY: the fd is an owned live PTY and size points to a Winsize for
        // the duration of this synchronous ioctl.
        if unsafe { libc::ioctl(self.fd.get_ref().as_raw_fd(), libc::TIOCSWINSZ, &size) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Owns one tmux client and its PTY. Dropping requests client termination, but
/// [`Self::detach`] should be awaited to guarantee that the client is reaped.
/// Neither operation kills the tmux server or the session's programs.
pub struct Attachment {
    pty: Pty,
    child: Child,
}

impl Attachment {
    /// Returns the byte stream and resize interface for this attachment.
    pub fn pty(&self) -> &Pty {
        &self.pty
    }

    /// Terminates and reaps only the attachment client, preserving the session.
    pub async fn detach(mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child.kill().await?;
        }
        Ok(())
    }
}
