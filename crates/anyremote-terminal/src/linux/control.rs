//! Programmatic tmux access, without its terminal frontend.
//!
//! A control connection owns only a tmux client. Commands and notifications
//! share one ordered pipe. Methods require exclusive access; `next_event` is
//! cancellation safe. Cancelling a command is NOT safe: drop that connection
//! rather than reusing its response stream or replaying input.
//!
//! tmux must already be installed. No runtime, timer or background task is
//! created here. The caller must continuously drain events. Memory limits fail
//! the connection instead of silently dropping terminal bytes. tmux itself may
//! disconnect a control client which falls too far behind.

mod protocol;
mod snapshot;

pub use snapshot::{PaneSnapshot, TerminalState};

use super::{Name, Size, Tmux};
use protocol::{Decoder, Record};
use std::{collections::VecDeque, io, process::Stdio};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout},
};

/// Stable pane identifier, independent of its window index or active pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaneId(pub u32);

impl std::fmt::Display for PaneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "%{}", self.0)
    }
}

/// Stable tmux window identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowId(pub u32);

impl std::fmt::Display for WindowId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "@{}", self.0)
    }
}

/// A running terminal owned by tmux. The PID is the pane's initial process.
#[derive(Clone, Debug)]
pub struct PaneInfo {
    /// Stable pane identifier.
    pub id: PaneId,
    /// Containing window.
    pub window: WindowId,
    /// Current character-cell dimensions.
    pub size: Size,
    /// Initial process PID, unchanged when a foreground program runs in its shell.
    pub pid: u32,
    /// Number of panes sharing the window layout.
    pub panes_in_window: u32,
    /// Whether tmux currently selects this pane in its window.
    pub active: bool,
}

/// Ordered events from the selected tmux session.
#[derive(Debug)]
pub enum Event {
    /// Original application bytes, with tmux's octal transport escaping removed.
    /// Chunks can split UTF-8 and terminal escape sequences.
    Output {
        /// Source terminal.
        pane: PaneId,
        /// Unmodified application bytes.
        bytes: Vec<u8>,
    },
    /// tmux metadata notification. This contains no application output. Consumers
    /// can refresh topology after layout/window/session changes, without polling.
    Notification(Vec<u8>),
    /// The control client exited; shells may still be running.
    Exit(Vec<u8>),
}

const MAX_PENDING: usize = 4 * 1024 * 1024;
const PANE_FORMAT: &str = "#{pane_id} #{window_id} #{pane_width} #{pane_height} #{pane_pid} #{window_panes} #{pane_active}";

/// Owns a control-mode client connected to one session, using pipes rather than
/// an outer terminal. Drop kills only this client; await `detach` to reap it.
pub struct Control {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    decoder: Decoder,
    pending: VecDeque<Event>,
    pending_bytes: usize,
}

impl Tmux {
    /// Connects to a named session, creating it when absent. Existing sessions
    /// and their configuration remain intact. No tmux UI is rendered.
    pub async fn control(&self, session: &Name) -> io::Result<Control> {
        let mut child = tokio::process::Command::new("tmux")
            .args(["-C", "-L", self.socket.as_str(), "-f"])
            .arg(&self.configuration)
            .args(["new-session", "-A", "-s", session.as_str()])
            .env_remove("TMUX")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut control = Control {
            input: child.stdin.take().expect("piped stdin"),
            output: child.stdout.take().expect("piped stdout"),
            child,
            decoder: Decoder::default(),
            pending: VecDeque::new(),
            pending_bytes: 0,
        };
        control.response().await?;
        Ok(control)
    }
}

impl Control {
    async fn record(&mut self) -> io::Result<Record> {
        loop {
            if let Some(record) = self.decoder.next()? {
                return Ok(record);
            }
            let mut bytes = [0; 16 * 1024];
            let count = self.output.read(&mut bytes).await?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "tmux control pipe closed",
                ));
            }
            self.decoder.push(&bytes[..count])?;
        }
    }

    fn queue(&mut self, event: Event) -> io::Result<()> {
        self.pending_bytes += event_size(&event);
        if self.pending_bytes > MAX_PENDING || self.pending.len() >= 4096 {
            return Err(invalid(
                "tmux events were not drained; reconnect to resynchronize",
            ));
        }
        self.pending.push_back(event);
        Ok(())
    }

    async fn response(&mut self) -> io::Result<Vec<Vec<u8>>> {
        loop {
            match self.record().await? {
                Record::Response {
                    lines,
                    failed: false,
                } => return Ok(lines),
                Record::Response {
                    lines,
                    failed: true,
                } => {
                    return Err(io::Error::other(format!(
                        "tmux command failed: {}",
                        String::from_utf8_lossy(&lines.join(&b'\n'))
                    )));
                }
                Record::Event(Event::Exit(reason)) => {
                    return Err(io::Error::other(format!(
                        "tmux exited: {}",
                        String::from_utf8_lossy(&reason)
                    )));
                }
                Record::Event(event) => self.queue(event)?,
            }
        }
    }

    async fn command(&mut self, command: &str) -> io::Result<Vec<Vec<u8>>> {
        self.input.write_all(command.as_bytes()).await?;
        self.input.write_all(b"\n").await?;
        self.response().await
    }

    /// Lists all panes in this session, including background windows.
    pub async fn list_panes(&mut self) -> io::Result<Vec<PaneInfo>> {
        self.command(&format!("list-panes -s -F '{PANE_FORMAT}'"))
            .await?
            .iter()
            .map(|line| parse_pane(line))
            .collect()
    }

    /// Subscribes only to one pane's output. Existing queued events for other
    /// panes are discarded deliberately; use separate controls for independent
    /// streams. Panes created later may still emit events and must be filtered.
    pub async fn select_output(&mut self, pane: PaneId) -> io::Result<PaneInfo> {
        let panes = self.list_panes().await?;
        let selected = panes
            .iter()
            .find(|p| p.id == pane)
            .cloned()
            .ok_or_else(|| invalid("pane not in attached session"))?;
        for info in panes {
            let flag = if info.id == pane { "on" } else { "off" };
            self.command(&format!("refresh-client -A '{}:{flag}'", info.id))
                .await?;
        }
        self.pending
            .retain(|event| !matches!(event, Event::Output { pane: id, .. } if *id != pane));
        self.pending_bytes = self.pending.iter().map(event_size).sum();
        Ok(selected)
    }

    /// Delivers bytes to the pane's program, bypassing tmux prefix/key bindings.
    /// This does not switch the active pane of another attached tmux client.
    /// Input must contain 1..=16384 bytes. Cancellation can leave a delivered
    /// prefix; drop the control and never automatically replay that input.
    pub async fn input(&mut self, pane: PaneId, bytes: &[u8]) -> io::Result<()> {
        use std::fmt::Write;
        if bytes.is_empty() || bytes.len() > 16 * 1024 {
            return Err(invalid("input must contain 1..=16384 bytes"));
        }
        // Bounded chunks also keep an individual command below a pipe buffer.
        for chunk in bytes.chunks(512) {
            let mut command = format!("send-keys -H -t {pane}");
            for byte in chunk {
                write!(command, " {byte:02x}").unwrap();
            }
            self.command(&command).await?;
        }
        Ok(())
    }

    /// Resizes a single-pane window. This changes the shared tmux window, so
    /// local attachments observe it too. Split windows are rejected rather than
    /// silently changing sibling panes or destroying the user's layout.
    pub async fn resize_single_pane(&mut self, pane: PaneId, size: Size) -> io::Result<()> {
        let panes = self.list_panes().await?;
        let info = panes
            .iter()
            .find(|p| p.id == pane)
            .ok_or_else(|| invalid("pane disappeared"))?;
        if info.panes_in_window != 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "independent resize requires a single-pane tmux window",
            ));
        }
        self.command(&format!(
            "resize-window -t {} -x {} -y {}",
            info.window,
            size.columns(),
            size.rows()
        ))
        .await?;
        Ok(())
    }

    /// Takes a screen/state snapshot at an ordered boundary. Output already
    /// included in it is removed from the event queue; later output is retained.
    /// tmux executes this synchronous command list without application I/O in
    /// between. This avoids duplicate text at the snapshot/live-stream boundary.
    pub async fn snapshot(&mut self, pane: PaneId) -> io::Result<PaneSnapshot> {
        let command = format!(
            "display-message -p -t {pane} '{}' ; capture-pane -p -e -N -t {pane} ; capture-pane -p -e -N -a -q -t {pane} ; capture-pane -p -P -C -t {pane}\n",
            snapshot::STATE_FORMAT
        );
        self.input.write_all(command.as_bytes()).await?;
        let state = self.response().await?;
        let visible = self.response().await?;
        let saved = self.response().await?;
        let pending = self.response().await?;
        let snapshot = PaneSnapshot::parse(&state, visible, saved, pending)?;
        self.pending
            .retain(|event| !matches!(event, Event::Output { pane: id, .. } if *id == pane));
        self.pending_bytes = self.pending.iter().map(event_size).sum();
        Ok(snapshot)
    }

    /// Waits for one event. Cancellation consumes no event. Drain before issuing
    /// more commands when possible; command responses temporarily queue events.
    pub async fn next_event(&mut self) -> io::Result<Event> {
        if let Some(event) = self.pending.pop_front() {
            self.pending_bytes -= event_size(&event);
            return Ok(event);
        }
        match self.record().await? {
            Record::Event(event) => Ok(event),
            Record::Response { .. } => Err(invalid(
                "unexpected response; a previous command was cancelled",
            )),
        }
    }

    /// Kills and reaps only this control client. No pane, shell or server is killed.
    pub async fn detach(mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child.kill().await?;
        }
        Ok(())
    }
}

fn event_size(event: &Event) -> usize {
    match event {
        Event::Output { bytes, .. } => bytes.len() + 16,
        Event::Notification(bytes) | Event::Exit(bytes) => bytes.len() + 16,
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn parse_pane(line: &[u8]) -> io::Result<PaneInfo> {
    let text = std::str::from_utf8(line).map_err(|_| invalid("invalid pane metadata"))?;
    let fields: Vec<_> = text.split(' ').collect();
    if fields.len() != 7 {
        return Err(invalid("invalid pane metadata fields"));
    }
    let number = |value: &str| {
        value
            .parse::<u32>()
            .map_err(|_| invalid("invalid pane metadata number"))
    };
    Ok(PaneInfo {
        id: PaneId(number(
            fields[0]
                .strip_prefix('%')
                .ok_or_else(|| invalid("invalid pane id"))?,
        )?),
        window: WindowId(number(
            fields[1]
                .strip_prefix('@')
                .ok_or_else(|| invalid("invalid window id"))?,
        )?),
        size: Size::new(
            u16::try_from(number(fields[2])?).map_err(|_| invalid("pane too wide"))?,
            u16::try_from(number(fields[3])?).map_err(|_| invalid("pane too tall"))?,
        )?,
        pid: number(fields[4])?,
        panes_in_window: number(fields[5])?,
        active: number(fields[6])? != 0,
    })
}
