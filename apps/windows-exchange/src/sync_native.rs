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
            Ole::{OleInitialize, OleIsCurrentClipboard, OleSetClipboard, OleUninitialize},
        },
        UI::{
            Shell::{DragQueryFileW, HDROP},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

const WM_SYNC_COMMAND: u32 = WM_APP + 61;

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
        reply: mpsc::SyncSender<Result<Vec<u8>>>,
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
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(StaCommand::ReadLocalFormat {
            generation,
            format,
            reply: tx,
        });
        rx.recv_timeout(Duration::from_secs(10))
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
    active_remote_offer: Option<ClipboardOffer>,
    current_ole: Option<IDataObject>,
    /// Cache fetched PNG for the active remote offer generation so a target app
    /// requesting both `PNG` and `CF_DIBV5` in one paste only fetches once.
    cached_image: Option<(u64, Vec<u8>)>,
    shutting_down: bool,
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
            active_remote_offer: None,
            current_ole: None,
            cached_image: None,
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
    STA_STATE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            state.clear_remote_if_owned();
        }
        slot.borrow_mut().take();
    });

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
    match msg {
        WM_SYNC_COMMAND => {
            drain_commands();
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            STA_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.on_clipboard_update();
                }
            });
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
            STA_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.active_remote_offer = None;
                    state.cached_image = None;
                }
            });
            LRESULT(0)
        }
        // SAFETY: forwards all unhandled messages unchanged to Win32 default handler.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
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
            StaCommand::ApplyRemoteOffer(offer) => {
                STA_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.apply_remote_offer(offer);
                    }
                });
            }
            StaCommand::ClearRemote => {
                STA_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.clear_remote_if_owned();
                    }
                });
            }
            StaCommand::ReadLocalFormat {
                generation,
                format,
                reply,
            } => {
                let result = STA_STATE.with(|slot| {
                    let mut guard = slot.borrow_mut();
                    match guard.as_mut() {
                        Some(state) => state.read_local_format(generation, format),
                        None => bail!("clipboard sync stopped"),
                    }
                });
                let _ = reply.send(result);
            }
            StaCommand::Shutdown => {
                STA_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.shutting_down = true;
                        state.clear_remote_if_owned();
                    }
                });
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
        } else if win_format == atoms.png || win_format == CF_DIBV5 {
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
                .map(|(_, png)| png.clone())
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

    let raw_bytes = match cached_png {
        Some(png) => png,
        None => {
            let Ok(bytes) = fetcher.fetch_format(generation, logical) else {
                return;
            };
            if logical == ClipboardFormat::Image {
                STA_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut()
                        && state
                            .active_remote_offer
                            .as_ref()
                            .is_some_and(|o| o.generation == generation)
                    {
                        state.cached_image = Some((generation, bytes.clone()));
                    }
                });
            }
            bytes
        }
    };

    let win_bytes = match logical {
        ClipboardFormat::Text => {
            let Ok(text) = String::from_utf8(raw_bytes) else {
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
                raw_bytes
            } else if win_format == CF_DIBV5 {
                let Ok(img) = image_codec::decode_png(&raw_bytes) else {
                    return;
                };
                let Ok(dibv5) = image_codec::encode_dibv5(img.width, img.height, &img.rgba) else {
                    return;
                };
                dibv5
            } else {
                return;
            }
        }
        ClipboardFormat::Html | ClipboardFormat::Rtf => {
            let mut out = raw_bytes;
            if out.last() != Some(&0) {
                out.push(0);
            }
            out
        }
    };

    if let Ok(mem) = alloc_moveable(&win_bytes) {
        // SAFETY: inside `WM_RENDERFORMAT`, Windows already holds the clipboard open
        // for the requesting app. Do NOT call `OpenClipboard` or `CloseClipboard`.
        // Ownership of `mem` transfers to User32 on success.
        unsafe {
            if SetClipboardData(win_format, Some(HANDLE(mem.0))).is_err() {
                let _ = GlobalFree(Some(mem));
            }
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

fn open_clipboard_retry(hwnd: HWND) -> Result<OpenedClipboard> {
    for attempt in 0..5 {
        // SAFETY: opens session clipboard associated with our live message-only HWND.
        if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
            return Ok(OpenedClipboard);
        }
        if attempt < 4 {
            thread::sleep(Duration::from_millis(8));
        }
    }
    // SAFETY: final OpenClipboard attempt returning exact Win32 error.
    unsafe { OpenClipboard(Some(hwnd)).context("OpenClipboard")? };
    Ok(OpenedClipboard)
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

impl StaState {
    fn owns_clipboard(&self) -> bool {
        // SAFETY: read-only clipboard ownership queries on this STA thread.
        unsafe {
            if GetClipboardOwner() == Ok(self.hwnd) {
                return true;
            }
            if let Some(obj) = &self.current_ole
                && OleIsCurrentClipboard(obj).is_ok()
            {
                return true;
            }
            false
        }
    }

    fn apply_remote_offer(&mut self, offer: ClipboardOffer) {
        if offer.validate().is_err() {
            return;
        }
        self.cached_image = None;

        if !offer.files.is_empty() {
            let Ok(obj) = virtual_files::create_virtual_files_data_object(
                offer.generation,
                offer.files.clone(),
                Arc::clone(&self.fetcher),
            ) else {
                return;
            };
            // SAFETY: publishes COM `IDataObject` on this STA thread's clipboard.
            if unsafe { OleSetClipboard(&obj) }.is_ok() {
                // SAFETY: read-only sequence counter query.
                self.our_seq = Some(unsafe { GetClipboardSequenceNumber() });
                self.current_ole = Some(obj);
                self.active_remote_offer = Some(offer);
            }
            return;
        }

        // Delayed rendering for non-file formats.
        self.current_ole = None;
        let Ok(_open) = open_clipboard_retry(self.hwnd) else {
            return;
        };
        // SAFETY: holds open clipboard owned by `self.hwnd`; passing `None` registers
        // delayed-rendering placeholders resolved on demand in `WM_RENDERFORMAT`.
        unsafe {
            if EmptyClipboard().is_err() {
                return;
            }
            for format in &offer.formats {
                match format {
                    ClipboardFormat::Text => {
                        let _ = SetClipboardData(CF_UNICODETEXT, None);
                    }
                    ClipboardFormat::Image => {
                        let _ = SetClipboardData(self.atoms.png, None);
                        let _ = SetClipboardData(CF_DIBV5, None);
                    }
                    ClipboardFormat::Html => {
                        let _ = SetClipboardData(self.atoms.html, None);
                    }
                    ClipboardFormat::Rtf => {
                        let _ = SetClipboardData(self.atoms.rtf, None);
                    }
                }
            }
            if let Ok(marker) = alloc_moveable(&[1u8])
                && SetClipboardData(self.atoms.sync_marker, Some(HANDLE(marker.0))).is_err()
            {
                let _ = GlobalFree(Some(marker));
            }
        }
        drop(_open);
        // SAFETY: read-only sequence counter query immediately after publication.
        self.our_seq = Some(unsafe { GetClipboardSequenceNumber() });
        self.active_remote_offer = Some(offer);
    }

    fn clear_remote_if_owned(&mut self) {
        self.active_remote_offer = None;
        self.cached_image = None;
        if let Some(obj) = self.current_ole.take() {
            // SAFETY: clears OLE clipboard only if our virtual-files object is still active.
            unsafe {
                if OleIsCurrentClipboard(&obj).is_ok() {
                    let _ = OleSetClipboard(None);
                    self.our_seq = Some(GetClipboardSequenceNumber());
                }
            }
            return;
        }
        // SAFETY: clears delayed-rendering clipboard only if our HWND still owns it.
        unsafe {
            if GetClipboardOwner() == Ok(self.hwnd)
                && let Ok(_open) = open_clipboard_retry(self.hwnd)
            {
                let _ = EmptyClipboard();
                drop(_open);
                self.our_seq = Some(GetClipboardSequenceNumber());
            }
        }
    }

    fn on_clipboard_update(&mut self) {
        if self.shutting_down {
            return;
        }
        // SAFETY: read-only sequence counter query for echo suppression.
        let seq = unsafe { GetClipboardSequenceNumber() };
        if self.our_seq == Some(seq) || self.owns_clipboard() {
            return;
        }

        // A real local application updated the clipboard.
        self.active_remote_offer = None;
        self.current_ole = None;
        self.cached_image = None;
        self.our_seq = None;

        let Ok(_open) = open_clipboard_retry(self.hwnd) else {
            return;
        };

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
        if available.contains(&self.atoms.sync_marker) {
            return;
        }

        // Respect password manager & Windows Clipboard History privacy markers.
        if is_excluded_clipboard(&available, &self.atoms) {
            drop(_open);
            let _ = self.events.try_send(LocalClipboardEvent::Cleared);
            return;
        }

        // Check files (`CF_HDROP`) first — collect metadata ONLY (zero file bytes read!).
        if available.contains(&CF_HDROP) {
            let hdrop_paths = read_hdrop_paths();
            drop(_open);
            if let Ok(raw_paths) = hdrop_paths
                && let Ok((entries, file_paths)) = files::describe_virtual_sources(&raw_paths)
                && !entries.is_empty()
            {
                self.local_generation = self.local_generation.saturating_add(1).max(1);
                let offer = ClipboardOffer {
                    generation: self.local_generation,
                    formats: Vec::new(),
                    files: entries,
                };
                if offer.validate().is_ok() {
                    let _ = self
                        .events
                        .try_send(LocalClipboardEvent::Offer { offer, file_paths });
                    return;
                }
            }
            let _ = self.events.try_send(LocalClipboardEvent::Cleared);
            return;
        }

        drop(_open);

        let mut formats = Vec::new();
        if available.contains(&CF_UNICODETEXT) {
            formats.push(ClipboardFormat::Text);
        }
        if available.contains(&self.atoms.png)
            || available.contains(&CF_DIBV5)
            || available.contains(&CF_DIB)
        {
            formats.push(ClipboardFormat::Image);
        }
        if available.contains(&self.atoms.html) {
            formats.push(ClipboardFormat::Html);
        }
        if available.contains(&self.atoms.rtf) {
            formats.push(ClipboardFormat::Rtf);
        }

        if formats.is_empty() {
            let _ = self.events.try_send(LocalClipboardEvent::Cleared);
            return;
        }

        self.local_generation = self.local_generation.saturating_add(1).max(1);
        let offer = ClipboardOffer {
            generation: self.local_generation,
            formats,
            files: Vec::new(),
        };
        let _ = self.events.try_send(LocalClipboardEvent::Offer {
            offer,
            file_paths: Vec::new(),
        });
    }

    fn read_local_format(&self, generation: u64, format: ClipboardFormat) -> Result<Vec<u8>> {
        ensure!(
            generation == self.local_generation && !self.owns_clipboard(),
            "requested clipboard generation is stale"
        );
        let _open = open_clipboard_retry(self.hwnd)?;

        // SAFETY: reads requested format from open clipboard with strict size bounds.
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
                    Ok(text.into_bytes())
                }
                ClipboardFormat::Image => {
                    if let Ok(raw) = read_global_bytes(self.atoms.png, MAX_IMAGE_BYTES as usize)
                        && image_codec::decode_png(&raw).is_ok()
                    {
                        return Ok(raw);
                    }
                    let max_dib = (anyremote_session::exchange::MAX_IMAGE_PIXELS_RGBA as usize)
                        .saturating_add(4096);
                    for dib_fmt in [CF_DIBV5, CF_DIB] {
                        if let Ok(raw) = read_global_bytes(dib_fmt, max_dib)
                            && let Ok(img) = image_codec::decode_dib(&raw)
                        {
                            return Ok(img.png);
                        }
                    }
                    bail!("clipboard contains no decodable image")
                }
                ClipboardFormat::Html => {
                    let mut raw = read_global_bytes(self.atoms.html, MAX_RICH_BYTES as usize)?;
                    if let Some(nul) = raw.iter().position(|b| *b == 0) {
                        raw.truncate(nul);
                    }
                    ensure!(!raw.is_empty(), "empty HTML clipboard payload");
                    Ok(raw)
                }
                ClipboardFormat::Rtf => {
                    let mut raw = read_global_bytes(self.atoms.rtf, MAX_RICH_BYTES as usize)?;
                    if let Some(nul) = raw.iter().position(|b| *b == 0) {
                        raw.truncate(nul);
                    }
                    ensure!(!raw.is_empty(), "empty RTF clipboard payload");
                    Ok(raw)
                }
            }
        }
    }
}

fn is_excluded_clipboard(available: &[u32], atoms: &FormatAtoms) -> bool {
    if (atoms.exclude_monitor != 0 && available.contains(&atoms.exclude_monitor))
        || (atoms.viewer_ignore != 0 && available.contains(&atoms.viewer_ignore))
    {
        return true;
    }
    if atoms.can_include_history != 0 && available.contains(&atoms.can_include_history) {
        // SAFETY: reads tiny 4-byte DWORD flag from currently open clipboard.
        if let Ok(raw) = unsafe { read_global_bytes(atoms.can_include_history, 16) }
            && raw.len() >= 4
            && u32::from_le_bytes(raw[..4].try_into().unwrap()) == 0
        {
            return true;
        }
    }
    false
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
