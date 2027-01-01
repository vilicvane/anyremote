//! Dedicated STA thread driving native Windows clipboard monitoring
//! (`AddClipboardFormatListener`), Win32 Delayed Rendering (`WM_RENDERFORMAT`),
//! echo suppression, password-manager exclusion, and OLE virtual file clipboard
//! publication (`OleSetClipboard`).

use crate::{
    files, image_codec,
    virtual_files::{self, RemoteFetcher},
};
use anyhow::{Context, Result, bail, ensure};
use anyremote_session::clipboard_sync::{
    ClipboardFormat, ClipboardOffer, MAX_IMAGE_BYTES, MAX_RICH_BYTES, MAX_TEXT_BYTES,
};
use std::{
    cell::RefCell,
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::mpsc as tokio_mpsc;
use windows::{
    Win32::{
        Foundation::*,
        System::{
            Com::IDataObject,
            DataExchange::*,
            Memory::*,
            Ole::{OleInitialize, OleSetClipboard, OleUninitialize},
        },
        UI::{
            Shell::{DragQueryFileW, HDROP},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

const CF_BITMAP: u32 = 2;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

const WM_SYNC_COMMAND: u32 = WM_APP + 61;
const LOCAL_RAW_READ_TIMEOUT: Duration = Duration::from_secs(15);

enum RawLocalFormat {
    Ready(Vec<u8>),
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

/// Events emitted by the STA clipboard thread when the local OS clipboard
/// changes due to a real local application (never our own remote mirror).
#[derive(Debug)]
pub enum LocalClipboardEvent {
    Offer {
        offer: ClipboardOffer,
        /// Parallel to `offer.files`: `Some(abs_path)` for files, `None` for dirs.
        file_paths: Vec<Option<PathBuf>>,
    },
    Cleared,
}

enum StaCommand {
    ApplyRemoteOffer(ClipboardOffer),
    ClearRemote,
    ReadLocalFormat {
        generation: u64,
        format: ClipboardFormat,
        dib_only: bool,
        reply: mpsc::SyncSender<Result<RawLocalFormat>>,
    },
    Shutdown,
}

struct SharedQueue {
    commands: Mutex<VecDeque<StaCommand>>,
}

/// Handle to the in-process STA clipboard synchronization thread.
pub(crate) struct NativeClipboardSync {
    hwnd: isize,
    queue: Arc<SharedQueue>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl NativeClipboardSync {
    pub(crate) fn start(
        fetcher: Arc<dyn RemoteFetcher>,
        events: tokio_mpsc::Sender<LocalClipboardEvent>,
    ) -> Result<Self> {
        let queue = Arc::new(SharedQueue {
            commands: Mutex::new(VecDeque::new()),
        });
        let worker_queue = Arc::clone(&queue);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize>>(1);

        let thread = thread::Builder::new()
            .name("anyremote-clipboard-sync-sta".into())
            .spawn(move || run_sta_loop(worker_queue, fetcher, events, ready_tx))
            .context("spawn clipboard sync STA thread")?;

        match ready_rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self {
                hwnd,
                queue,
                thread: Mutex::new(Some(thread)),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                bail!("clipboard sync STA thread exited before initialization")
            }
        }
    }

    pub(crate) fn shutdown(&self) {
        let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        self.post(StaCommand::Shutdown);
        let _ = thread.join();
    }

    pub(crate) fn apply_remote_offer(&self, offer: ClipboardOffer) {
        self.post(StaCommand::ApplyRemoteOffer(offer));
    }

    pub(crate) fn clear_remote(&self) {
        self.post(StaCommand::ClearRemote);
    }

    pub(crate) fn read_local_format(
        &self,
        generation: u64,
        format: ClipboardFormat,
    ) -> Result<Vec<u8>> {
        let raw = self.read_local_raw(generation, format, false)?;
        match raw {
            RawLocalFormat::Ready(bytes) => Ok(bytes),
            RawLocalFormat::Png(raw_png) => match image_codec::decode_png(&raw_png) {
                Ok(img) => Ok(img.png),
                Err(png_err) => {
                    crate::diag!(
                        "clipboard_sync local PNG decode failed gen={generation}; falling back to DIB: {png_err:#}"
                    );
                    match self.read_local_raw(generation, format, true)? {
                        RawLocalFormat::Dib(raw_dib) => Ok(image_codec::decode_dib(&raw_dib)?.png),
                        _ => Err(png_err),
                    }
                }
            },
            RawLocalFormat::Dib(raw_dib) => Ok(image_codec::decode_dib(&raw_dib)?.png),
        }
    }

    fn read_local_raw(
        &self,
        generation: u64,
        format: ClipboardFormat,
        dib_only: bool,
    ) -> Result<RawLocalFormat> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(StaCommand::ReadLocalFormat {
            generation,
            format,
            dib_only,
            reply: tx,
        });
        rx.recv_timeout(LOCAL_RAW_READ_TIMEOUT)
            .context("local clipboard read timed out")?
    }

    fn post(&self, cmd: StaCommand) {
        {
            let mut guard = self
                .queue
                .commands
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.push_back(cmd);
        }
        // SAFETY: `self.hwnd` stays live until `Shutdown` is processed in Drop.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_SYNC_COMMAND,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

impl Drop for NativeClipboardSync {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Copy)]
struct FormatAtoms {
    png: u32,
    image_png: u32,
    html: u32,
    rtf: u32,
    exclude_monitor: u32,
    viewer_ignore: u32,
    can_include_history: u32,
    sync_marker: u32,
}

impl FormatAtoms {
    fn register() -> Result<Self> {
        // SAFETY: static wide format literals return session-stable clipboard format atoms.
        unsafe {
            let png = RegisterClipboardFormatW(w!("PNG"));
            let image_png = RegisterClipboardFormatW(w!("image/png"));
            let html = RegisterClipboardFormatW(w!("HTML Format"));
            let rtf = RegisterClipboardFormatW(w!("Rich Text Format"));
            let exclude_monitor =
                RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
            let viewer_ignore = RegisterClipboardFormatW(w!("Clipboard Viewer Ignore"));
            let can_include_history = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
            let sync_marker = RegisterClipboardFormatW(w!("AnyRemoteClipboardSyncMarker"));
            ensure!(
                png != 0 && html != 0 && rtf != 0 && sync_marker != 0,
                "cannot register clipboard sync formats"
            );
            Ok(Self {
                png,
                image_png,
                html,
                rtf,
                exclude_monitor,
                viewer_ignore,
                can_include_history,
                sync_marker,
            })
        }
    }
}

struct StaState {
    hwnd: HWND,
    atoms: FormatAtoms,
    queue: Arc<SharedQueue>,
    fetcher: Arc<dyn RemoteFetcher>,
    events: tokio_mpsc::Sender<LocalClipboardEvent>,
    local_generation: u64,
    our_seq: Option<u32>,
    last_local_seq: Option<u32>,
    active_remote_offer: Option<ClipboardOffer>,
    current_ole: Option<IDataObject>,
    /// Cache fetched PNG for the active remote offer generation so a target app
    /// requesting `PNG`, `CF_DIBV5`, and `CF_DIB` in one paste only fetches once.
    cached_image: Option<(u64, Arc<Vec<u8>>)>,
    /// True while this STA thread is actively replacing or clearing its own
    /// clipboard ownership via `EmptyClipboard` / `OleSetClipboard`. Prevents
    /// synchronous `WM_DESTROYCLIPBOARD` / `WM_CLIPBOARDUPDATE` callbacks from
    /// clearing incoming state or echoing our own write.
    publishing: bool,
    shutting_down: bool,
}

struct PublishingGuard;

impl Drop for PublishingGuard {
    fn drop(&mut self) {
        STA_STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.publishing = false;
            }
        });
    }
}

thread_local! {
    static STA_STATE: RefCell<Option<StaState>> = const { RefCell::new(None) };
}

fn run_sta_loop(
    queue: Arc<SharedQueue>,
    fetcher: Arc<dyn RemoteFetcher>,
    events: tokio_mpsc::Sender<LocalClipboardEvent>,
    ready_tx: mpsc::SyncSender<Result<isize>>,
) {
    #[cfg(test)]
    if let Err(err) = crate::native_tests::require_private_desktop() {
        let _ = ready_tx.send(Err(err));
        return;
    }

    // SAFETY: initializes COM/OLE STA exclusively for this dedicated thread.
    if let Err(err) = unsafe { OleInitialize(None) } {
        let _ = ready_tx.send(Err(anyhow::Error::from(err).context("OleInitialize")));
        return;
    }

    struct OleGuard;
    impl Drop for OleGuard {
        fn drop(&mut self) {
            // SAFETY: balances successful `OleInitialize` on this STA thread.
            unsafe {
                OleUninitialize();
            }
        }
    }
    let _ole = OleGuard;

    let atoms = match FormatAtoms::register() {
        Ok(a) => a,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let class_name = w!("AnyRemoteClipboardSyncWindow");
    let class = WNDCLASSW {
        lpfnWndProc: Some(sync_wnd_proc),
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: registers a process-local message-only window class (ignore ALREADY_EXISTS).
    unsafe {
        let _ = RegisterClassW(&class);
    }

    // SAFETY: creates a private message-only HWND owned by this STA thread.
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(err) => {
            let _ = ready_tx.send(Err(anyhow::Error::from(err).context("CreateWindowExW")));
            return;
        }
    };

    // SAFETY: registers this message-only HWND to receive `WM_CLIPBOARDUPDATE`.
    if let Err(err) = unsafe { AddClipboardFormatListener(hwnd) } {
        // SAFETY: destroys owned HWND on listener registration failure.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = ready_tx.send(Err(
            anyhow::Error::from(err).context("AddClipboardFormatListener")
        ));
        return;
    }

    STA_STATE.with(|slot| {
        *slot.borrow_mut() = Some(StaState {
            hwnd,
            atoms,
            queue,
            fetcher,
            events,
            local_generation: 0,
            our_seq: None,
            last_local_seq: None,
            active_remote_offer: None,
            current_ole: None,
            cached_image: None,
            publishing: false,
            shutting_down: false,
        });
    });

    let _ = ready_tx.send(Ok(hwnd.0 as isize));

    let mut msg = MSG::default();
    // SAFETY: standard Win32 STA message pump dispatching clipboard + COM RPC messages.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Ensure remote placeholder is cleared cleanly before destroying HWND/OLE.
    // Never hold `STA_STATE` borrowed across `EmptyClipboard`/`OleSetClipboard`
    // or COM object release because Win32 synchronously dispatches
    // `WM_DESTROYCLIPBOARD` back into `sync_wnd_proc`.
    clear_remote_if_owned();
    let retired = STA_STATE.with(|slot| slot.borrow_mut().take());
    drop(retired);

    // SAFETY: unregisters listener and destroys owned message-only HWND before `OleUninitialize`.
    unsafe {
        let _ = RemoveClipboardFormatListener(hwnd);
        let _ = DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn sync_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Never allow a Rust panic to unwind across an `extern "system"` WndProc
    // boundary (which aborts the entire host/client process via `__fastfail`).
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_SYNC_COMMAND => {
            drain_commands();
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            handle_clipboard_update();
            LRESULT(0)
        }
        WM_RENDERFORMAT => {
            let format = wparam.0 as u32;
            render_delayed_format(format);
            LRESULT(0)
        }
        WM_RENDERALLFORMATS => {
            // Never stall process exit or window teardown fetching remote data.
            LRESULT(0)
        }
        WM_DESTROYCLIPBOARD => {
            // Drop any retired COM object outside the `RefCell` borrow.
            let retired_ole = STA_STATE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let state = guard.as_mut()?;
                if state.publishing {
                    return None;
                }
                state.active_remote_offer = None;
                state.cached_image = None;
                state.current_ole.take()
            });
            drop(retired_ole);
            LRESULT(0)
        }
        // SAFETY: forwards all unhandled messages unchanged to Win32 default handler.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }))
    .unwrap_or(LRESULT(0))
}

fn drain_commands() {
    let queue = STA_STATE.with(|slot| slot.borrow().as_ref().map(|s| Arc::clone(&s.queue)));
    let Some(queue) = queue else {
        return;
    };
    loop {
        let cmd = queue
            .commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        let Some(cmd) = cmd else {
            break;
        };
        match cmd {
            StaCommand::ApplyRemoteOffer(offer) => apply_remote_offer(offer),
            StaCommand::ClearRemote => clear_remote_if_owned(),
            StaCommand::ReadLocalFormat {
                generation,
                format,
                dib_only,
                reply,
            } => {
                let result = read_local_raw_on_sta(generation, format, dib_only);
                let _ = reply.send(result);
            }
            StaCommand::Shutdown => {
                STA_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.shutting_down = true;
                    }
                });
                clear_remote_if_owned();
                // SAFETY: terminates this thread's own `GetMessageW` loop.
                unsafe {
                    PostQuitMessage(0);
                }
                break;
            }
        }
    }
}

fn render_delayed_format(win_format: u32) {
    // Extract fetcher + generation + cached PNG without holding the RefCell
    // borrow across potentially blocking network fetch or Win32 calls.
    let plan = STA_STATE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.shutting_down {
            return None;
        }
        let offer = state.active_remote_offer.as_ref()?;
        let atoms = state.atoms;
        let logical = if win_format == CF_UNICODETEXT {
            ClipboardFormat::Text
        } else if win_format == atoms.png || win_format == CF_DIBV5 || win_format == CF_DIB {
            ClipboardFormat::Image
        } else if win_format == atoms.html {
            ClipboardFormat::Html
        } else if win_format == atoms.rtf {
            ClipboardFormat::Rtf
        } else {
            return None;
        };
        if !offer.formats.contains(&logical) {
            return None;
        }
        let cached_png = if logical == ClipboardFormat::Image {
            state
                .cached_image
                .as_ref()
                .filter(|(cached_gen, _)| *cached_gen == offer.generation)
                .map(|(_, png)| Arc::clone(png))
        } else {
            None
        };
        Some((
            offer.generation,
            logical,
            atoms,
            Arc::clone(&state.fetcher),
            cached_png,
        ))
    });

    let Some((generation, logical, atoms, fetcher, cached_png)) = plan else {
        return;
    };

    let raw_bytes: Arc<Vec<u8>> = match cached_png {
        Some(png) => png,
        None => {
            let bytes = match fetcher.fetch_format(generation, logical) {
                Ok(bytes) => Arc::new(bytes),
                Err(err) => {
                    crate::diag!(
                        "clipboard_sync render_delayed_format fetch failed gen={generation} win_fmt={win_format} fmt={logical:?}: {err:#}"
                    );
                    return;
                }
            };
            if logical == ClipboardFormat::Image {
                STA_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut()
                        && state
                            .active_remote_offer
                            .as_ref()
                            .is_some_and(|o| o.generation == generation)
                    {
                        state.cached_image = Some((generation, Arc::clone(&bytes)));
                    }
                });
            }
            bytes
        }
    };

    let win_bytes = match logical {
        ClipboardFormat::Text => {
            let Ok(text) = std::str::from_utf8(&raw_bytes) else {
                crate::diag!("clipboard_sync render_delayed_format invalid UTF-8 gen={generation}");
                return;
            };
            if text.contains('\0') {
                return;
            }
            text.encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        }
        ClipboardFormat::Image => {
            if win_format == atoms.png {
                raw_bytes.as_ref().clone()
            } else if win_format == CF_DIBV5 || win_format == CF_DIB {
                let img = match image_codec::decode_png(&raw_bytes) {
                    Ok(img) => img,
                    Err(err) => {
                        crate::diag!(
                            "clipboard_sync render_delayed_format decode_png failed gen={generation} win_fmt={win_format}: {err:#}"
                        );
                        return;
                    }
                };
                let encoded = if win_format == CF_DIBV5 {
                    image_codec::encode_dibv5(img.width, img.height, &img.rgba)
                } else {
                    image_codec::encode_dib(img.width, img.height, &img.rgba)
                };
                match encoded {
                    Ok(dib) => dib,
                    Err(err) => {
                        crate::diag!(
                            "clipboard_sync render_delayed_format encode_dib failed gen={generation} win_fmt={win_format}: {err:#}"
                        );
                        return;
                    }
                }
            } else {
                return;
            }
        }
        ClipboardFormat::Html | ClipboardFormat::Rtf => {
            let mut out = raw_bytes.as_ref().clone();
            if out.last() != Some(&0) {
                out.push(0);
            }
            out
        }
    };

    match alloc_moveable(&win_bytes) {
        Ok(mem) => {
            // SAFETY: inside `WM_RENDERFORMAT`, Windows already holds the clipboard open
            // for the requesting app. Do NOT call `OpenClipboard` or `CloseClipboard`.
            // Ownership of `mem` transfers to User32 on success.
            unsafe {
                if let Err(err) = SetClipboardData(win_format, Some(HANDLE(mem.0))) {
                    let _ = GlobalFree(Some(mem));
                    crate::diag!(
                        "clipboard_sync SetClipboardData failed in WM_RENDERFORMAT gen={generation} win_fmt={win_format}: {err}"
                    );
                }
            }
        }
        Err(err) => {
            crate::diag!(
                "clipboard_sync alloc_moveable failed in WM_RENDERFORMAT gen={generation} win_fmt={win_format}: {err:#}"
            );
        }
    }
}

fn alloc_moveable(bytes: &[u8]) -> Result<HGLOBAL> {
    // SAFETY: allocates movable global buffer and copies slice bytes before unlock.
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let ptr = GlobalLock(mem).cast::<u8>();
        if ptr.is_null() {
            let _ = GlobalFree(Some(mem));
            bail!("GlobalLock returned null");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        let _ = GlobalUnlock(mem);
        Ok(mem)
    }
}

struct OpenedClipboard;
impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        // SAFETY: pairs with successful `OpenClipboard`.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

const OPEN_CLIPBOARD_BACKOFF_MS: [u32; 11] = [0, 4, 8, 16, 32, 64, 128, 200, 250, 300, 500];

/// Waits up to `delay_ms` on the STA thread while dispatching inbound
/// cross-thread `QS_SENDMESSAGE` calls (`WM_RENDERFORMAT`, `WM_DESTROYCLIPBOARD`,
/// STA COM RPC) without dequeuing posted messages. This prevents an AB-BA stall
/// when another process holds `OpenClipboard` waiting on our `WM_RENDERFORMAT`.
fn wait_pumping_sent_messages(delay_ms: u32) {
    let deadline = std::time::Instant::now() + Duration::from_millis(u64::from(delay_ms));
    loop {
        // SAFETY: `PM_NOREMOVE | PM_QS_SENDMESSAGE` dispatches inbound sent
        // messages on this STA thread without removing queued posted messages.
        unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait_ms = remaining.as_millis().min(u128::from(delay_ms)) as u32;
        if wait_ms == 0 {
            break;
        }
        // SAFETY: sleeps on this STA thread until `wait_ms` elapses or an
        // inbound `QS_SENDMESSAGE` arrives.
        let woken = unsafe {
            MsgWaitForMultipleObjectsEx(None, wait_ms, QS_SENDMESSAGE, MWMO_INPUTAVAILABLE)
        };
        if woken == WAIT_TIMEOUT {
            break;
        }
    }
}

fn open_clipboard_retry(hwnd: HWND) -> Result<OpenedClipboard> {
    let mut last_err = None;
    for &delay_ms in &OPEN_CLIPBOARD_BACKOFF_MS {
        if delay_ms > 0 {
            wait_pumping_sent_messages(delay_ms);
        }
        // SAFETY: opens session clipboard associated with our live message-only HWND.
        match unsafe { OpenClipboard(Some(hwnd)) } {
            Ok(()) => return Ok(OpenedClipboard),
            Err(err) => last_err = Some(err),
        }
    }
    Err(anyhow::Error::from(
        last_err.expect("at least one OpenClipboard attempt"),
    ))
    .context("OpenClipboard")
}

unsafe fn read_global_bytes(format: u32, max_bytes: usize) -> Result<Vec<u8>> {
    // SAFETY: caller holds open clipboard guard on this thread.
    unsafe {
        let handle = GetClipboardData(format)?;
        let mem = HGLOBAL(handle.0);
        let size = GlobalSize(mem);
        ensure!(
            (1..=max_bytes).contains(&size),
            "clipboard payload size out of range"
        );
        let ptr = GlobalLock(mem).cast::<u8>();
        ensure!(!ptr.is_null(), "GlobalLock returned null");
        let slice = std::slice::from_raw_parts(ptr, size).to_vec();
        let _ = GlobalUnlock(mem);
        Ok(slice)
    }
}

fn ole_is_current_clipboard(obj: &IDataObject) -> bool {
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleIsCurrentClipboard(pdataobj: *mut std::ffi::c_void) -> windows::core::HRESULT;
    }
    // SAFETY: `obj` is a valid COM `IDataObject` queried on this STA thread.
    // `ole32!OleIsCurrentClipboard` returns `S_OK` (0) iff `obj` is currently
    // on the clipboard and `S_FALSE` (1) otherwise; `windows-rs` wraps it with
    // `.ok()`, which erroneously maps `S_FALSE` to `Ok(())`.
    unsafe { OleIsCurrentClipboard(windows::core::Interface::as_raw(obj)) == S_OK }
}

fn retire_orphaned_ole(old_ole: Option<IDataObject>) {
    if let Some(prev) = old_ole.as_ref()
        && ole_is_current_clipboard(prev)
    {
        // SAFETY: `prev` is still our live OLE clipboard object on this STA thread.
        let seq = unsafe {
            let _ = OleSetClipboard(None);
            GetClipboardSequenceNumber()
        };
        STA_STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.our_seq = Some(seq);
                state.last_local_seq = None;
            }
        });
    }
    drop(old_ole);
}

fn owns_clipboard(hwnd: HWND, current_ole: Option<&IDataObject>) -> bool {
    // SAFETY: read-only clipboard ownership queries on this STA thread.
    unsafe {
        if GetClipboardOwner() == Ok(hwnd) {
            return true;
        }
        if let Some(obj) = current_ole
            && ole_is_current_clipboard(obj)
        {
            return true;
        }
        false
    }
}

fn apply_remote_offer(offer: ClipboardOffer) {
    if offer.validate().is_err() {
        return;
    }
    let prep = STA_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.shutting_down {
            return None;
        }
        state.publishing = true;
        state.active_remote_offer = None;
        state.cached_image = None;
        let old_ole = state.current_ole.take();
        Some((state.hwnd, state.atoms, Arc::clone(&state.fetcher), old_ole))
    });
    let Some((hwnd, atoms, fetcher, old_ole)) = prep else {
        return;
    };
    let _publishing = PublishingGuard;

    if !offer.files.is_empty() {
        let obj = match virtual_files::create_virtual_files_data_object(
            offer.generation,
            offer.files.clone(),
            fetcher,
        ) {
            Ok(obj) => obj,
            Err(err) => {
                crate::diag!(
                    "clipboard_sync apply_remote_offer virtual_files failed gen={}: {err:#}",
                    offer.generation
                );
                retire_orphaned_ole(old_ole);
                return;
            }
        };
        // SAFETY: publishes COM `IDataObject` on this STA thread's clipboard without
        // holding any `STA_STATE` borrow (Win32/OLE may synchronously re-enter WndProc).
        match unsafe { OleSetClipboard(&obj) } {
            Ok(()) => {
                drop(old_ole);
                // SAFETY: read-only sequence counter query.
                let seq = unsafe { GetClipboardSequenceNumber() };
                STA_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.our_seq = Some(seq);
                        state.last_local_seq = None;
                        state.current_ole = Some(obj);
                        state.active_remote_offer = Some(offer);
                    }
                });
            }
            Err(err) => {
                crate::diag!(
                    "clipboard_sync OleSetClipboard failed gen={}: {err}",
                    offer.generation
                );
                retire_orphaned_ole(old_ole);
            }
        }
        return;
    }

    // Delayed rendering for non-file formats. No `STA_STATE` borrow is held across
    // `OpenClipboard` / `EmptyClipboard` / `SetClipboardData` / `CloseClipboard`
    // because `EmptyClipboard` synchronously dispatches `WM_DESTROYCLIPBOARD` to
    // `sync_wnd_proc` whenever `hwnd` already owns the clipboard.
    let _open = match open_clipboard_retry(hwnd) {
        Ok(open) => open,
        Err(err) => {
            crate::diag!(
                "clipboard_sync apply_remote_offer skipped gen={}: {err:#}",
                offer.generation
            );
            retire_orphaned_ole(old_ole);
            return;
        }
    };
    // SAFETY: holds open clipboard owned by `hwnd`; passing `None` registers
    // delayed-rendering placeholders resolved on demand in `WM_RENDERFORMAT`.
    unsafe {
        if let Err(err) = EmptyClipboard() {
            drop(_open);
            crate::diag!(
                "clipboard_sync EmptyClipboard failed gen={}: {err}",
                offer.generation
            );
            retire_orphaned_ole(old_ole);
            return;
        }
        for format in &offer.formats {
            match format {
                ClipboardFormat::Text => {
                    let _ = SetClipboardData(CF_UNICODETEXT, None);
                }
                ClipboardFormat::Image => {
                    let _ = SetClipboardData(atoms.png, None);
                    let _ = SetClipboardData(CF_DIBV5, None);
                    let _ = SetClipboardData(CF_DIB, None);
                }
                ClipboardFormat::Html => {
                    let _ = SetClipboardData(atoms.html, None);
                }
                ClipboardFormat::Rtf => {
                    let _ = SetClipboardData(atoms.rtf, None);
                }
            }
        }
        if let Ok(marker) = alloc_moveable(&[1u8])
            && SetClipboardData(atoms.sync_marker, Some(HANDLE(marker.0))).is_err()
        {
            let _ = GlobalFree(Some(marker));
        }
    }
    drop(_open);
    drop(old_ole);
    // SAFETY: read-only sequence counter query immediately after publication.
    let seq = unsafe { GetClipboardSequenceNumber() };
    STA_STATE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            state.our_seq = Some(seq);
            state.last_local_seq = None;
            state.active_remote_offer = Some(offer);
        }
    });
}

fn clear_remote_if_owned() {
    let prep = STA_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        state.publishing = true;
        state.active_remote_offer = None;
        state.cached_image = None;
        let old_ole = state.current_ole.take();
        Some((state.hwnd, old_ole))
    });
    let Some((hwnd, old_ole)) = prep else {
        return;
    };
    let _publishing = PublishingGuard;

    if let Some(obj) = old_ole {
        let new_seq = if ole_is_current_clipboard(&obj) {
            // SAFETY: clears OLE clipboard only while our virtual-files object is
            // confirmed current (`S_OK`), without holding any `STA_STATE` borrow.
            unsafe {
                let _ = OleSetClipboard(None);
                Some(GetClipboardSequenceNumber())
            }
        } else {
            None
        };
        drop(obj);
        if let Some(seq) = new_seq {
            STA_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.our_seq = Some(seq);
                    state.last_local_seq = None;
                }
            });
        }
        return;
    }

    // SAFETY: clears delayed-rendering clipboard only if our HWND still owns it,
    // without holding any `STA_STATE` borrow across `EmptyClipboard` (`WM_DESTROYCLIPBOARD`).
    let new_seq = unsafe {
        if GetClipboardOwner() == Ok(hwnd)
            && let Ok(_open) = open_clipboard_retry(hwnd)
        {
            let _ = EmptyClipboard();
            drop(_open);
            Some(GetClipboardSequenceNumber())
        } else {
            None
        }
    };
    if let Some(seq) = new_seq {
        STA_STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.our_seq = Some(seq);
                state.last_local_seq = None;
            }
        });
    }
}

fn handle_clipboard_update() {
    // SAFETY: read-only sequence counter query for fast echo/duplicate suppression.
    let seq = unsafe { GetClipboardSequenceNumber() };
    let snap = STA_STATE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.shutting_down
            || state.publishing
            || state.our_seq == Some(seq)
            || state.last_local_seq == Some(seq)
        {
            return None;
        }
        Some((
            state.hwnd,
            state.atoms,
            state.current_ole.clone(),
            state.events.clone(),
        ))
    });
    let Some((hwnd, atoms, current_ole, events)) = snap else {
        return;
    };
    let still_ours = owns_clipboard(hwnd, current_ole.as_ref());
    drop(current_ole);
    if still_ours {
        return;
    }

    // Open the clipboard BEFORE wiping `active_remote_offer`, pumping inbound
    // `QS_SENDMESSAGE` across retries and never bailing prematurely when a
    // sibling listener (`cbdhsvc`) renders a delayed format and bumps `seq`.
    let _open = match open_clipboard_retry(hwnd) {
        Ok(open) => open,
        Err(err) => {
            crate::diag!("clipboard_sync handle_clipboard_update skipped seq={seq}: {err:#}");
            return;
        }
    };

    // SAFETY: read-only sequence counter query while clipboard is open.
    let actual_seq = unsafe { GetClipboardSequenceNumber() };
    let current_ole_after = STA_STATE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        if state.shutting_down
            || state.publishing
            || state.our_seq == Some(actual_seq)
            || state.last_local_seq == Some(actual_seq)
        {
            return None;
        }
        Some(state.current_ole.clone())
    });
    let Some(current_ole_after) = current_ole_after else {
        return;
    };
    let still_ours_after = owns_clipboard(hwnd, current_ole_after.as_ref());
    drop(current_ole_after);
    if still_ours_after {
        return;
    }

    // Enumerate format IDs ONLY without calling GetClipboardData on large payloads.
    let mut available = Vec::new();
    // SAFETY: enumerates formats while clipboard is open on this thread.
    unsafe {
        let mut fmt = 0u32;
        loop {
            fmt = EnumClipboardFormats(fmt);
            if fmt == 0 {
                break;
            }
            available.push(fmt);
        }
    }

    // Ignore clipboard updates published by any AnyRemote clipboard sync
    // instance (prevents ping-pong even during same-desktop loopback tests).
    if available.contains(&atoms.sync_marker) {
        return;
    }

    // Confirmed external local application update: retire any active remote
    // state outside the `RefCell` borrow and record `actual_seq` for dedup.
    let retired_ole = STA_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        state.active_remote_offer = None;
        state.cached_image = None;
        state.our_seq = None;
        state.last_local_seq = Some(actual_seq);
        state.current_ole.take()
    });
    drop(retired_ole);

    // Respect password manager & Windows Clipboard History privacy markers.
    if let Some(reason) = excluded_clipboard_reason(&available, &atoms) {
        drop(_open);
        crate::diag!(
            "clipboard_sync local_update excluded seq={actual_seq} reason={reason} formats_count={}",
            available.len()
        );
        let _ = events.try_send(LocalClipboardEvent::Cleared);
        return;
    }

    let has_image = available.contains(&atoms.png)
        || (atoms.image_png != 0 && available.contains(&atoms.image_png))
        || available.contains(&CF_DIBV5)
        || available.contains(&CF_DIB)
        || available.contains(&CF_BITMAP);

    // Check `CF_HDROP` metadata while clipboard is open, then release the
    // clipboard lock before inspecting filesystem metadata.
    let hdrop_result = if available.contains(&CF_HDROP) {
        Some(read_hdrop_paths())
    } else {
        None
    };
    drop(_open);

    if let Some(hdrop_paths) = hdrop_result {
        match hdrop_paths.and_then(|raw| files::describe_virtual_sources(&raw)) {
            Ok((entries, file_paths)) if !entries.is_empty() => {
                // Screenshot tools and chat apps often write pixel data alongside
                // a single temp/auto-saved image path in `CF_HDROP`; Explorer
                // never places image formats when copying files. Prefer `Image`
                // so pasting screenshots into browsers/editors/chat apps works.
                let single_file_with_image = has_image && entries.len() == 1 && !entries[0].is_dir;
                if single_file_with_image {
                    crate::diag!(
                        "clipboard_sync local_update seq={actual_seq} single_file_hdrop+image -> preferring Image"
                    );
                } else {
                    if let Some(generation) = next_local_generation() {
                        let offer = ClipboardOffer {
                            generation,
                            formats: Vec::new(),
                            files: entries,
                        };
                        if offer.validate().is_ok() {
                            let _ =
                                events.try_send(LocalClipboardEvent::Offer { offer, file_paths });
                            return;
                        }
                    } else {
                        return;
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                crate::diag!(
                    "clipboard_sync local_update hdrop rejected seq={actual_seq} has_image={has_image}: {err:#}"
                );
            }
        }
    }

    let mut formats = Vec::new();
    if available.contains(&CF_UNICODETEXT) {
        formats.push(ClipboardFormat::Text);
    }
    if has_image {
        formats.push(ClipboardFormat::Image);
    }
    if available.contains(&atoms.html) {
        formats.push(ClipboardFormat::Html);
    }
    if available.contains(&atoms.rtf) {
        formats.push(ClipboardFormat::Rtf);
    }

    if formats.is_empty() {
        let _ = events.try_send(LocalClipboardEvent::Cleared);
        return;
    }

    let Some(generation) = next_local_generation() else {
        return;
    };
    let offer = ClipboardOffer {
        generation,
        formats,
        files: Vec::new(),
    };
    let _ = events.try_send(LocalClipboardEvent::Offer {
        offer,
        file_paths: Vec::new(),
    });
}

fn next_local_generation() -> Option<u64> {
    STA_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;
        if state.shutting_down || state.publishing || state.active_remote_offer.is_some() {
            return None;
        }
        state.local_generation = state.local_generation.saturating_add(1).max(1);
        Some(state.local_generation)
    })
}

/// Copies only raw clipboard bytes on the STA thread and immediately releases
/// the session clipboard lock; expensive PNG/DIB decoding and re-encoding run
/// off the STA thread on the caller's blocking worker.
fn read_local_raw_on_sta(
    generation: u64,
    format: ClipboardFormat,
    dib_only: bool,
) -> Result<RawLocalFormat> {
    let snap = STA_STATE.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;
        Some((
            state.hwnd,
            state.atoms,
            state.local_generation,
            state.current_ole.clone(),
        ))
    });
    let Some((hwnd, atoms, local_generation, current_ole)) = snap else {
        bail!("clipboard sync stopped");
    };
    let ours = owns_clipboard(hwnd, current_ole.as_ref());
    drop(current_ole);
    ensure!(
        generation == local_generation && !ours,
        "requested clipboard generation is stale"
    );
    let _open = open_clipboard_retry(hwnd)?;

    // SAFETY: reads requested format from open clipboard with strict size bounds,
    // without holding any `STA_STATE` borrow across reentrant delayed-render fetches.
    unsafe {
        match format {
            ClipboardFormat::Text => {
                let handle = GetClipboardData(CF_UNICODETEXT)?;
                let mem = HGLOBAL(handle.0);
                let bytes = GlobalSize(mem);
                ensure!(
                    (2..=2 * (MAX_TEXT_BYTES as usize + 1)).contains(&bytes),
                    "clipboard text exceeds limit"
                );
                let ptr = GlobalLock(mem).cast::<u16>();
                ensure!(!ptr.is_null(), "cannot lock clipboard text");
                let units = std::slice::from_raw_parts(ptr, bytes / 2);
                let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
                let text = String::from_utf16(&units[..end])?;
                let _ = GlobalUnlock(mem);
                ensure!(
                    text.len() as u64 <= MAX_TEXT_BYTES && !text.contains('\0'),
                    "clipboard text exceeds limit"
                );
                Ok(RawLocalFormat::Ready(text.into_bytes()))
            }
            ClipboardFormat::Image => {
                if !dib_only {
                    for png_fmt in [atoms.png, atoms.image_png] {
                        if png_fmt != 0
                            && let Ok(raw) = read_global_bytes(png_fmt, MAX_IMAGE_BYTES as usize)
                            && let Ok(exact_len) = image_codec::exact_png_len(&raw)
                        {
                            return Ok(RawLocalFormat::Png(raw[..exact_len].to_vec()));
                        }
                    }
                }
                let max_dib = (anyremote_session::exchange::MAX_IMAGE_PIXELS_RGBA as usize)
                    .saturating_add(16 * 1024 * 1024);
                for dib_fmt in [CF_DIBV5, CF_DIB] {
                    if let Ok(raw) = read_global_bytes(dib_fmt, max_dib) {
                        return Ok(RawLocalFormat::Dib(raw));
                    }
                }
                bail!("clipboard contains no readable image format")
            }
            ClipboardFormat::Html => {
                let mut raw = read_global_bytes(atoms.html, MAX_RICH_BYTES as usize)?;
                if let Some(nul) = raw.iter().position(|b| *b == 0) {
                    raw.truncate(nul);
                }
                ensure!(!raw.is_empty(), "empty HTML clipboard payload");
                Ok(RawLocalFormat::Ready(raw))
            }
            ClipboardFormat::Rtf => {
                let mut raw = read_global_bytes(atoms.rtf, MAX_RICH_BYTES as usize)?;
                if let Some(nul) = raw.iter().position(|b| *b == 0) {
                    raw.truncate(nul);
                }
                ensure!(!raw.is_empty(), "empty RTF clipboard payload");
                Ok(RawLocalFormat::Ready(raw))
            }
        }
    }
}

fn excluded_clipboard_reason(available: &[u32], atoms: &FormatAtoms) -> Option<&'static str> {
    if atoms.exclude_monitor != 0 && available.contains(&atoms.exclude_monitor) {
        return Some("ExcludeClipboardContentFromMonitorProcessing");
    }
    if atoms.viewer_ignore != 0 && available.contains(&atoms.viewer_ignore) {
        return Some("ClipboardViewerIgnore");
    }
    if atoms.can_include_history != 0 && available.contains(&atoms.can_include_history) {
        // SAFETY: reads tiny 4-byte DWORD flag from currently open clipboard.
        if let Ok(raw) = unsafe { read_global_bytes(atoms.can_include_history, 16) }
            && raw.len() >= 4
            && u32::from_le_bytes(raw[..4].try_into().unwrap()) == 0
        {
            return Some("CanIncludeInClipboardHistory=0");
        }
    }
    None
}

fn read_hdrop_paths() -> Result<Vec<PathBuf>> {
    // SAFETY: reads `CF_HDROP` file paths while clipboard is open on this thread.
    unsafe {
        let drop = HDROP(GetClipboardData(CF_HDROP)?.0);
        let count = DragQueryFileW(drop, u32::MAX, None) as usize;
        ensure!(
            (1..=anyremote_session::clipboard_sync::MAX_VIRTUAL_FILES).contains(&count),
            "clipboard file count exceeds limit"
        );
        let mut paths = Vec::with_capacity(count);
        for index in 0..count as u32 {
            let len = DragQueryFileW(drop, index, None) as usize;
            ensure!((1..=32767).contains(&len), "invalid clipboard path length");
            let mut buf = vec![0u16; len + 1];
            ensure!(
                DragQueryFileW(drop, index, Some(&mut buf)) as usize == len,
                "clipboard file list changed"
            );
            paths.push(PathBuf::from(String::from_utf16(&buf[..len])?));
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtual_files::RemoteByteStream;

    struct DummyFetcher;
    impl RemoteFetcher for DummyFetcher {
        fn fetch_format(&self, _generation: u64, _format: ClipboardFormat) -> Result<Vec<u8>> {
            bail!("unused")
        }

        fn open_file_stream(
            &self,
            _generation: u64,
            _index: u32,
            _offset: u64,
        ) -> Result<Box<dyn RemoteByteStream>> {
            bail!("unused")
        }
    }

    #[test]
    fn reentrant_destroy_clipboard_during_publish_never_panics_or_clobbers_state() -> Result<()> {
        // Create a real message-only HWND wired to `sync_wnd_proc` on an isolated test
        // thread without touching the user's desktop clipboard, and verify that
        // synchronous `WM_DESTROYCLIPBOARD` / `WM_CLIPBOARDUPDATE` re-entry during
        // publication and outside publication both succeed cleanly without `RefCell`
        // re-borrow panics.
        let handle = thread::spawn(|| -> Result<()> {
            let atoms = FormatAtoms::register()?;
            let class_name = w!("AnyRemoteClipboardSyncWindow");
            let class = WNDCLASSW {
                lpfnWndProc: Some(sync_wnd_proc),
                lpszClassName: class_name,
                ..Default::default()
            };
            // SAFETY: registers process-local message-only class for test HWND.
            unsafe {
                let _ = RegisterClassW(&class);
            }
            // SAFETY: creates message-only test HWND owned by this thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_name,
                    w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )?
            };

            let (tx, _rx) = tokio_mpsc::channel(4);
            let offer = ClipboardOffer {
                generation: 42,
                formats: vec![ClipboardFormat::Text],
                files: Vec::new(),
            };
            STA_STATE.with(|slot| {
                *slot.borrow_mut() = Some(StaState {
                    hwnd,
                    atoms,
                    queue: Arc::new(SharedQueue {
                        commands: Mutex::new(VecDeque::new()),
                    }),
                    fetcher: Arc::new(DummyFetcher),
                    events: tx,
                    local_generation: 0,
                    our_seq: None,
                    last_local_seq: None,
                    active_remote_offer: Some(offer.clone()),
                    current_ole: None,
                    cached_image: Some((42, Arc::new(vec![1, 2, 3]))),
                    publishing: true,
                    shutting_down: false,
                });
            });

            // 1. Synchronous `WM_DESTROYCLIPBOARD` + `WM_CLIPBOARDUPDATE` while `publishing == true`
            // (exact call stack triggered by Win32 `EmptyClipboard()` / `OleSetClipboard()`).
            // SAFETY: `hwnd` is a live message-only window owned by this thread.
            unsafe {
                SendMessageW(hwnd, WM_DESTROYCLIPBOARD, Some(WPARAM(0)), Some(LPARAM(0)));
                SendMessageW(hwnd, WM_CLIPBOARDUPDATE, Some(WPARAM(0)), Some(LPARAM(0)));
            }
            let still_active = STA_STATE.with(|slot| {
                slot.borrow().as_ref().is_some_and(|s| {
                    s.active_remote_offer.as_ref().map(|o| o.generation) == Some(42)
                })
            });
            ensure!(still_active, "publishing guard must protect active offer");

            // 2. Synchronous `WM_DESTROYCLIPBOARD` when another app takes ownership (`publishing == false`).
            STA_STATE.with(|slot| {
                if let Some(s) = slot.borrow_mut().as_mut() {
                    s.publishing = false;
                }
            });
            // SAFETY: `hwnd` is a live message-only window owned by this thread.
            unsafe {
                SendMessageW(hwnd, WM_DESTROYCLIPBOARD, Some(WPARAM(0)), Some(LPARAM(0)));
            }
            let cleared = STA_STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|s| s.active_remote_offer.is_none() && s.cached_image.is_none())
            });
            ensure!(
                cleared,
                "external WM_DESTROYCLIPBOARD must clear remote offer and image cache"
            );

            let retired = STA_STATE.with(|slot| slot.borrow_mut().take());
            drop(retired);
            // SAFETY: destroys owned test message-only window.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            Ok(())
        });

        handle
            .join()
            .map_err(|_| anyhow::anyhow!("sync_native test thread panicked"))?
    }

    #[test]
    fn ole_is_current_clipboard_distinguishes_s_false_and_preserves_local_clipboard() -> Result<()>
    {
        use anyremote_session::clipboard_sync::VirtualFileEntry;

        // Runs on an isolated STA thread WITHOUT calling `OleSetClipboard` so
        // the developer's live desktop clipboard is never modified.
        let handle = thread::spawn(|| -> Result<()> {
            // SAFETY: initializes STA OLE exclusively for this test thread; balanced below.
            unsafe { OleInitialize(None)? };
            struct OleGuard;
            impl Drop for OleGuard {
                fn drop(&mut self) {
                    // SAFETY: balances successful `OleInitialize` on this thread.
                    unsafe { OleUninitialize() };
                }
            }
            let _ole = OleGuard;

            let atoms = FormatAtoms::register()?;
            let class_name = w!("AnyRemoteClipboardSyncWindow");
            let class = WNDCLASSW {
                lpfnWndProc: Some(sync_wnd_proc),
                lpszClassName: class_name,
                ..Default::default()
            };
            // SAFETY: registers process-local message-only class for test HWND.
            unsafe {
                let _ = RegisterClassW(&class);
            }
            // SAFETY: creates message-only test HWND owned by this thread.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_name,
                    w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )?
            };

            let obj = virtual_files::create_virtual_files_data_object(
                18,
                vec![VirtualFileEntry {
                    rel_path: "sample.msi".into(),
                    is_dir: false,
                    size: 1024,
                    modified_filetime: 0,
                    attributes: 0,
                }],
                Arc::new(DummyFetcher),
            )?;

            // Because `obj` was never published with `OleSetClipboard` (identical to
            // a previously published object superseded by another local app),
            // `ole32!OleIsCurrentClipboard` returns `S_FALSE` (1). The raw helper
            // must return `false`, never conflating `S_FALSE` with `S_OK`.
            ensure!(
                !ole_is_current_clipboard(&obj),
                "OleIsCurrentClipboard S_FALSE must not be treated as current ownership"
            );
            ensure!(
                !owns_clipboard(hwnd, Some(&obj)),
                "stale current_ole must not make owns_clipboard return true"
            );

            // Seed STA_STATE as if `obj` had been placed earlier and a local app
            // subsequently took clipboard ownership at seq 77.
            let (tx, _rx) = tokio_mpsc::channel(4);
            STA_STATE.with(|slot| {
                *slot.borrow_mut() = Some(StaState {
                    hwnd,
                    atoms,
                    queue: Arc::new(SharedQueue {
                        commands: Mutex::new(VecDeque::new()),
                    }),
                    fetcher: Arc::new(DummyFetcher),
                    events: tx,
                    local_generation: 0,
                    our_seq: None,
                    last_local_seq: Some(77),
                    active_remote_offer: None,
                    current_ole: Some(obj),
                    cached_image: None,
                    publishing: false,
                    shutting_down: false,
                });
            });

            // SAFETY: read-only sequence query before `clear_remote_if_owned`.
            let seq_before = unsafe { GetClipboardSequenceNumber() };
            clear_remote_if_owned();
            // SAFETY: read-only sequence query after `clear_remote_if_owned`.
            let seq_after = unsafe { GetClipboardSequenceNumber() };

            let (ole_cleared, our_seq, last_local_seq) = STA_STATE.with(|slot| {
                let guard = slot.borrow();
                let s = guard.as_ref().expect("sta state present");
                (s.current_ole.is_none(), s.our_seq, s.last_local_seq)
            });
            ensure!(
                ole_cleared,
                "clear_remote_if_owned must drop stale current_ole"
            );
            ensure!(
                our_seq.is_none(),
                "our_seq must stay None when we did not own the clipboard"
            );
            ensure!(
                last_local_seq == Some(77),
                "clear_remote_if_owned must preserve last_local_seq when clipboard is locally owned"
            );
            ensure!(
                seq_before == seq_after,
                "clear_remote_if_owned must not touch the OS clipboard when OleIsCurrentClipboard returned S_FALSE"
            );

            let retired = STA_STATE.with(|slot| slot.borrow_mut().take());
            drop(retired);
            // SAFETY: destroys owned test message-only window.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            Ok(())
        });

        handle
            .join()
            .map_err(|_| anyhow::anyhow!("sync_native OLE S_FALSE test thread panicked"))?
    }
}
