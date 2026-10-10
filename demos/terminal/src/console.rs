//! Native Windows console bridge. Windows translates keys to VT input and
//! renders VT output; this demo does not reimplement a terminal emulator.
use crate::transport::{self, Identity, Message};
use anyhow::{Context, Result};
use std::{
    fs::File,
    io::{self, Write},
    os::windows::io::{AsRawHandle, FromRawHandle},
    sync::Arc,
    thread,
};
use tokio::sync::mpsc;
use windows::Win32::{
    Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0},
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    },
    System::{
        Console::*,
        IO::CancelSynchronousIo,
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
    },
};

struct Event(isize);
impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: this is the single owning wrapper for the created event.
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as _));
        }
    }
}

struct Console {
    input_file: File,
    output_file: File,
    input: HANDLE,
    output: HANDLE,
    input_mode: CONSOLE_MODE,
    output_mode: CONSOLE_MODE,
    input_cp: u32,
    output_cp: u32,
}

impl Console {
    fn open() -> Result<Self> {
        // SAFETY: console device handles are transferred to File owners, and
        // all out pointers reference initialized local storage. Open the actual
        // console: CreateProcess can retain a parent's redirected std handles
        // even when the child has been attached to a new ConPTY.
        unsafe {
            let input = CreateFileW(
                windows::core::w!("CONIN$"),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .context("open in Windows Terminal")?;
            let input_file = File::from_raw_handle(input.0);
            let output = CreateFileW(
                windows::core::w!("CONOUT$"),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )?;
            let output_file = File::from_raw_handle(output.0);
            let mut input_mode = CONSOLE_MODE(0);
            let mut output_mode = CONSOLE_MODE(0);
            GetConsoleMode(input, &mut input_mode).context("open in Windows Terminal")?;
            GetConsoleMode(output, &mut output_mode)?;
            let console = Self {
                input_file,
                output_file,
                input,
                output,
                input_mode,
                output_mode,
                input_cp: GetConsoleCP(),
                output_cp: GetConsoleOutputCP(),
            };
            SetConsoleCP(65001)?;
            SetConsoleOutputCP(65001)?;
            SetConsoleMode(
                input,
                ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS,
            )?;
            SetConsoleMode(
                output,
                ENABLE_PROCESSED_OUTPUT
                    | ENABLE_WRAP_AT_EOL_OUTPUT
                    | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                    | DISABLE_NEWLINE_AUTO_RETURN,
            )?;
            Ok(console)
        }
    }

    fn size(&self) -> Result<(u16, u16)> {
        size(self.output)
    }

    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        (&self.output_file).write_all(bytes)
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        // Exit the alternate buffer and modes that a disconnected TUI may
        // have left enabled, then restore the console host's original modes.
        let _ = self.write(b"\x1b[0m\x1b[?25h\x1b[?1l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1049l");
        // SAFETY: these borrowed console handles remain valid until exit.
        unsafe {
            let _ = SetConsoleMode(self.input, self.input_mode);
            let _ = SetConsoleMode(self.output, self.output_mode);
            let _ = SetConsoleCP(self.input_cp);
            let _ = SetConsoleOutputCP(self.output_cp);
        }
    }
}

fn size(output: HANDLE) -> Result<(u16, u16)> {
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: info is valid output storage and output is a live console handle.
    unsafe {
        GetConsoleScreenBufferInfo(output, &mut info)?;
    }
    Ok((
        (info.srWindow.Right - info.srWindow.Left + 1) as u16,
        (info.srWindow.Bottom - info.srWindow.Top + 1) as u16,
    ))
}

struct Input {
    receiver: mpsc::Receiver<Result<Message>>,
    cancel: Arc<Event>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Input {
    fn start(console: &Console) -> Result<Self> {
        // SAFETY: an unnamed manual-reset event requires no borrowed storage.
        let cancel = Arc::new(Event(
            unsafe { CreateEventW(None, true, false, None)? }.0 as isize,
        ));
        let (sender, receiver) = mpsc::channel(8);
        let stop = cancel.clone();
        let input = console.input_file.try_clone()?;
        let output = console.output_file.try_clone()?;
        let worker = thread::Builder::new()
            .name("terminal-input".into())
            .spawn(move || {
                let result = read_input(
                    HANDLE(input.as_raw_handle()),
                    HANDLE(output.as_raw_handle()),
                    &stop,
                    &sender,
                );
                if let Err(error) = result {
                    let _ = sender.blocking_send(Err(error));
                }
            })?;
        Ok(Self {
            receiver,
            cancel,
            worker: Some(worker),
        })
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.receiver.close();
        // SAFETY: event and worker handles stay owned throughout these calls.
        // Wakes the event wait and cancels a synchronous console read, if any.
        unsafe {
            let _ = SetEvent(HANDLE(self.cancel.0 as _));
            if let Some(worker) = self.worker.as_ref() {
                let _ = CancelSynchronousIo(HANDLE(worker.as_raw_handle()));
            }
        }
        // The CLI has one attachment per process. Do not block runtime shutdown
        // on a Windows console host that refuses cancellation.
        if self
            .worker
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            let _ = self.worker.take().unwrap().join();
        }
    }
}

fn read_input(
    input: HANDLE,
    output: HANDLE,
    cancel: &Event,
    sender: &mpsc::Sender<Result<Message>>,
) -> Result<()> {
    let mut dimensions = size(output)?;
    let mut unicode = UnicodeInput::default();
    loop {
        // SAFETY: this thread is the sole reader of the console input queue.
        // Windows performs VT key encoding. ReadConsoleW preserves UTF-16
        // surrogate pairs split across native input events; ReadFile's CP_UTF8
        // conversion can replace each isolated surrogate before we receive it.
        unsafe {
            let wake = WaitForMultipleObjects(&[HANDLE(cancel.0 as _), input], false, INFINITE);
            if wake == WAIT_OBJECT_0 {
                return Ok(());
            }
            anyhow::ensure!(wake.0 == WAIT_OBJECT_0.0 + 1, "console wait failed");
            let mut records = [INPUT_RECORD::default()];
            let mut count = 0;
            PeekConsoleInputW(input, &mut records, &mut count)?;
            if count == 0 {
                continue;
            }
            let record = records[0];
            let key = record.Event.KeyEvent;
            let produces_key = record.EventType == KEY_EVENT as u16
                && key.bKeyDown.as_bool()
                && !matches!(key.wVirtualKeyCode, 0x10..=0x14 | 0x5b..=0x5d | 0x90..=0x91 | 0xa0..=0xa5);
            if produces_key {
                let mut units = [0u16; 4096];
                ReadConsoleW(
                    input,
                    units.as_mut_ptr().cast(),
                    units.len() as u32,
                    &mut count,
                    None,
                )?;
                // A console read may consume a resize event together with keys.
                // Send the observed size before forwarding those keys.
                let current = size(output)?;
                if current != dimensions {
                    dimensions = current;
                    sender.blocking_send(Ok(Message::Resize(current.0, current.1)))?;
                }
                let encoded = unicode.push(&units[..count as usize]);
                let bytes = encoded.as_slice();
                // Ctrl+] is a local detach command; it is never sent remotely.
                if let Some(offset) = bytes.iter().position(|b| *b == 0x1d) {
                    if offset > 0 {
                        sender.blocking_send(Ok(Message::Input(bytes[..offset].to_vec())))?;
                    }
                    sender.blocking_send(Ok(Message::Detach))?;
                    return Ok(());
                }
                if !bytes.is_empty() {
                    sender.blocking_send(Ok(Message::Input(bytes.to_vec())))?;
                }
            } else {
                ReadConsoleInputW(input, &mut records, &mut count)?;
            }
            let current = size(output)?;
            if current != dimensions {
                dimensions = current;
                sender.blocking_send(Ok(Message::Resize(current.0, current.1)))?;
            }
        }
    }
}

#[derive(Default)]
struct UnicodeInput {
    high: Option<u16>,
}

impl UnicodeInput {
    fn push(&mut self, units: &[u16]) -> Vec<u8> {
        let mut text = String::new();
        for &unit in units {
            if let Some(high) = self.high.take() {
                if (0xdc00..=0xdfff).contains(&unit) {
                    let code = 0x10000 + (((high as u32 - 0xd800) << 10) | (unit as u32 - 0xdc00));
                    text.push(char::from_u32(code).unwrap());
                    continue;
                }
                text.push(char::REPLACEMENT_CHARACTER);
            }
            if (0xd800..=0xdbff).contains(&unit) {
                self.high = Some(unit);
            } else {
                text.push(char::from_u32(unit as u32).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
        }
        text.into_bytes()
    }
}

pub async fn run(
    address: std::net::SocketAddr,
    identity: Identity,
    pane: Option<u32>,
) -> Result<()> {
    let console = Console::open()?;
    console.write(
        format!("AnyRemote Terminal -> {address} | Ctrl+] detaches; tmux keeps running.\r\n")
            .as_bytes(),
    )?;
    let (columns, rows) = console.size()?;
    let mut link = transport::connect_pane(address, &identity, columns, rows, pane).await?;
    let mut input = Input::start(&console)?;
    let upstream = async {
        while let Some(message) = input.receiver.recv().await {
            let message = message?;
            transport::write_message(&mut link.send, &message).await?;
            if matches!(message, Message::Detach) {
                link.send.finish()?;
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    link.connection.closed(),
                )
                .await;
                break;
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let downstream = async {
        let mut bytes = [0; transport::MAX_INPUT];
        loop {
            match link.recv.read(&mut bytes).await {
                Ok(Some(count)) => console.write(&bytes[..count])?,
                Ok(None) => break,
                Err(quinn::ReadError::ConnectionLost(
                    quinn::ConnectionError::ApplicationClosed(close),
                )) if close.error_code == 0u32.into() => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! { result = upstream => result, result = downstream => result };
    drop(input);
    console.write(
        b"\x1b[?1049l\r\nDetached. Reopen the launcher to continue the same tmux session.\r\n",
    )?;
    drop(console);
    result
}

#[cfg(test)]
mod tests {
    use super::UnicodeInput;
    #[test]
    fn surrogate_pairs_survive_read_boundaries() {
        let mut input = UnicodeInput::default();
        assert!(input.push(&[0xd83d]).is_empty());
        assert_eq!(input.push(&[0xde00, 0x4e2d]), "😀中".as_bytes());
        assert!(input.push(&[0xd83d]).is_empty());
        assert_eq!(input.push(&[0x61]), "�a".as_bytes());
    }
}
