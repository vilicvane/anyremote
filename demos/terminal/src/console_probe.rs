//! Hidden ConPTY acceptance harness for the actual Windows console client.
use anyhow::{Context, Result};
use std::{
    fs::File,
    io::{Read, Write},
    mem::size_of,
    net::SocketAddr,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    time::Duration,
};
use tokio::sync::mpsc;
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::{Console::*, Pipes::CreatePipe, Threading::*},
    },
    core::{PCWSTR, PWSTR},
};

struct PseudoConsole(HPCON);
impl Drop for PseudoConsole {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns this pseudoconsole exactly once.
        unsafe {
            ClosePseudoConsole(self.0);
        }
    }
}

struct Attributes {
    pointer: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<usize>,
}
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: pointer refers into still-live initialized owned storage.
        unsafe {
            DeleteProcThreadAttributeList(self.pointer);
        }
    }
}

fn pipe() -> Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: valid output pointers; returned handles transfer into RAII owners.
    unsafe {
        CreatePipe(&mut read, &mut write, None, 0)?;
        Ok((
            OwnedHandle::from_raw_handle(read.0),
            OwnedHandle::from_raw_handle(write.0),
        ))
    }
}

struct Terminal {
    input: File,
    output: Option<mpsc::Receiver<Vec<u8>>>,
    parser: vt100::Parser,
    process: OwnedHandle,
    console: PseudoConsole,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.output.take();
        // SAFETY: only the test-owned child is terminated, if still running.
        // Dropping the receiver releases any blocked pipe reader before ConPTY closes.
        unsafe {
            let handle = HANDLE(self.process.as_raw_handle());
            if WaitForSingleObject(handle, 0) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(handle, 1);
            }
        }
    }
}

impl Terminal {
    fn start(address: SocketAddr, identity: &Path) -> Result<Self> {
        let executable = std::env::current_exe()?;
        let identity = std::fs::canonicalize(identity)?;
        // File paths cannot contain quotes, and neither ends with a separator.
        let mut command: Vec<u16> = format!(
            "\"{}\" connect --address {address} --identity \"{}\"",
            executable.display(),
            identity.display()
        )
        .encode_utf16()
        .chain(Some(0))
        .collect();
        let (input_read, input_write) = pipe()?;
        let (output_read, output_write) = pipe()?;
        // SAFETY: handles and all startup buffers remain alive through the
        // synchronous calls. CreateProcess borrows the attribute list only.
        let (console, process) = unsafe {
            let console = PseudoConsole(CreatePseudoConsole(
                COORD { X: 100, Y: 30 },
                HANDLE(input_read.as_raw_handle()),
                HANDLE(output_write.as_raw_handle()),
                0,
            )?);
            let mut length = 0;
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut length);
            let mut storage = vec![0usize; length.div_ceil(size_of::<usize>())];
            let pointer = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
            InitializeProcThreadAttributeList(Some(pointer), 1, None, &mut length)?;
            let attributes = Attributes {
                pointer,
                _storage: storage,
            };
            UpdateProcThreadAttribute(
                attributes.pointer,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                Some(console.0.0 as *const _),
                size_of::<HPCON>(),
                None,
                None,
            )?;
            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.lpAttributeList = attributes.pointer;
            let mut info = PROCESS_INFORMATION::default();
            CreateProcessW(
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT,
                None,
                PCWSTR::null(),
                &startup.StartupInfo,
                &mut info,
            )?;
            let process = OwnedHandle::from_raw_handle(info.hProcess.0);
            drop(OwnedHandle::from_raw_handle(info.hThread.0));
            (console, process)
        };
        drop(input_read);
        drop(output_write);
        let (send, output) = mpsc::channel(8);
        std::thread::spawn(move || {
            let mut reader = File::from(output_read);
            let mut bytes = [0; 16 * 1024];
            while let Ok(count) = reader.read(&mut bytes) {
                if count == 0 || send.blocking_send(bytes[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            input: File::from(input_write),
            output: Some(output),
            parser: vt100::Parser::new(30, 100, 1000),
            process,
            console,
        })
    }

    fn input(&mut self, text: &str) -> Result<()> {
        self.input.write_all(text.as_bytes())?;
        Ok(())
    }

    async fn until(&mut self, needle: &str) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if self.parser.screen().contents().contains(needle) {
                    return Ok::<_, anyhow::Error>(());
                }
                let bytes = self
                    .output
                    .as_mut()
                    .unwrap()
                    .recv()
                    .await
                    .context("console closed")?;
                self.parser.process(&bytes);
            }
        })
        .await
        .with_context(|| {
            format!(
                "waiting for {needle}; console: {:?}",
                self.parser.screen().contents()
            )
        })?
    }
}

pub async fn run(address: SocketAddr, identity: &Path, report: &Path) -> Result<()> {
    let token = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let mut terminal = Terminal::start(address, identity)?;
    terminal.until("AR_READY>").await?;
    terminal.input(&format!("printf '\\nCONSOLE''_{token}_中文😀\\n'\r"))?;
    terminal.until(&format!("CONSOLE_{token}_中文😀")).await?;
    // Home, Delete and End must be encoded by the Windows console's VT input
    // path, including application-cursor mode selected by tmux.
    terminal.input(&format!(
        "Xprintf '\\nKEYS''_{token}\\n'\x1b[H\x1b[3~\x1b[F\r"
    ))?;
    terminal.until(&format!("KEYS_{token}")).await?;
    terminal.input("vim -Nu NONE -n -i NONE\r")?;
    terminal.until("VIM - Vi IMproved").await?;
    terminal.input(":set laststatus=2 statusline=SIZE:%{&lines}x%{&columns}\r")?;
    terminal.until("SIZE:29x100").await?;
    // SAFETY: console is live and dimensions are valid positive cell counts.
    unsafe {
        ResizePseudoConsole(terminal.console.0, COORD { X: 110, Y: 36 })?;
    }
    terminal.parser.set_size(36, 110);
    // Observe tmux's redraw before sending any key: resize must work when idle.
    terminal.until("110x36").await?;
    terminal.until("SIZE:35x110").await?;
    terminal.input("\u{1c}\u{e}:q!\r")?;
    terminal.until("AR_READY>").await?;
    terminal.input(&format!("bash -c 'trap \"exit 130\" INT; printf \"RUN_\"\"{token}\\n\"; read -r line'; printf '\\nINT''_{token}\\n'\r"))?;
    terminal.until(&format!("RUN_{token}")).await?;
    terminal.input("\u{3}")?;
    terminal.until(&format!("INT_{token}")).await?;
    terminal.input("\u{1d}")?;
    terminal.until("Detached.").await?;
    // This test deadline checks that input cancellation lets the real client exit.
    // SAFETY: the process handle remains owned and live throughout this wait.
    let exited = unsafe { WaitForSingleObject(HANDLE(terminal.process.as_raw_handle()), 3000) }
        == WAIT_OBJECT_0;
    anyhow::ensure!(exited, "console client did not exit after detach");
    std::fs::write(
        report,
        serde_json::to_vec_pretty(&serde_json::json!({
            "success": true, "checks": ["real Windows client in ConPTY", "Unicode input/output", "Home/Delete/End", "resize", "Ctrl+C", "Ctrl+] detach and process exit"]
        }))?,
    )?;
    eprintln!("PASS: Windows console input, rendering, resize and cancellation");
    Ok(())
}
