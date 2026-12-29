use super::{Grant, Observer};
use anyremote_debug_client::EmbeddedExchange;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, S_FALSE, S_OK, WPARAM},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            StationsAndDesktops::{GetThreadDesktop, SetThreadDesktop},
            Threading::GetCurrentThreadId,
        },
        UI::{
            Controls::*,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                GetWindowThreadProcessId, IDCANCEL, IDCLOSE, PostMessageW, SendMessageW, WM_APP,
                WM_CLOSE, WM_NCDESTROY,
            },
        },
    },
    core::{HRESULT, PCWSTR, w},
};

const RESULT: u32 = WM_APP + 0x415;
const SUBCLASS: usize = 0x4158;
const SEND: i32 = 100;

#[derive(Default)]
struct Status {
    hwnd: Option<isize>,
    revoked: bool,
    completed: Option<Result<(), String>>,
}
impl Status {
    fn wake(&self) {
        if let Some(hwnd) = self.hwnd {
            // SAFETY: the dialog callback clears this field before destruction.
            // No pointer crosses threads. The status lock pins the HWND for posting.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), RESULT, WPARAM(0), LPARAM(0));
            }
        }
    }
}
pub(super) struct Prompt {
    pub(super) owner: isize,
    pub(super) grant: Grant,
    pub(super) drop_client_point: Option<[i32; 2]>,
    thread: u32,
    status: Mutex<Status>,
}
impl Prompt {
    pub(super) fn new(owner: isize, grant: Grant, drop_client_point: Option<[i32; 2]>) -> Self {
        // SAFETY: the receiving viewer thread owns the dropped-on HWND.
        let thread = unsafe { GetCurrentThreadId() };
        Self {
            owner,
            grant,
            drop_client_point,
            thread,
            status: Mutex::default(),
        }
    }
    pub(super) fn close(&self) {
        let mut status = self.status.lock().unwrap();
        status.revoked = true;
        status.wake();
    }
    fn complete(&self, result: Result<(), String>) {
        let mut status = self.status.lock().unwrap();
        if !status.revoked {
            status.completed = Some(result);
            status.wake();
        }
    }
    #[cfg(test)]
    pub(super) fn hwnd(&self) -> Option<HWND> {
        self.status.lock().unwrap().hwnd.map(|h| HWND(h as *mut _))
    }
}

struct Dialog {
    observer: Arc<Observer>,
    pending: Arc<Prompt>,
    files: RefCell<Option<Vec<PathBuf>>>,
    operation: Cell<Option<u64>>,
    cancelling: Cell<bool>,
}

pub(super) fn start(
    observer: Arc<Observer>,
    pending: Arc<Prompt>,
    files: Result<Vec<PathBuf>, &'static str>,
) {
    let worker = observer.clone();
    let request = pending.clone();
    let result = std::thread::Builder::new()
        .name("remote-file-drop".into())
        .spawn(move || {
            let (files, invalid) = match files {
                Ok(files) => (Some(files), None),
                Err(reason) => (None, Some(reason)),
            };
            let dialog = Dialog {
                observer: worker,
                pending: request,
                files: RefCell::new(files),
                operation: Cell::new(None),
                cancelling: Cell::new(false),
            };
            if let Err(error) = dialog.show(invalid) {
                diagnostic!("Cannot display the file transfer confirmation: {error}");
            }
            dialog
                .observer
                .observed
                .lock()
                .unwrap()
                .file_drop
                .pending
                .take_if(|p| Arc::ptr_eq(p, &dialog.pending));
        });
    if let Err(error) = result {
        observer
            .observed
            .lock()
            .unwrap()
            .file_drop
            .pending
            .take_if(|p| Arc::ptr_eq(p, &pending));
        diagnostic!("Cannot open file transfer confirmation: {error}");
    }
}

fn label(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(160)
        .collect()
}

impl Dialog {
    fn show(&self, invalid: Option<&str>) -> windows::core::Result<()> {
        let owner = HWND(self.pending.owner as *mut _);
        // SAFETY: this new worker has no USER or COM objects. It joins the
        // receiving window's desktop without switching the user's input desktop.
        unsafe {
            if self.pending.status.lock().unwrap().revoked
                || GetWindowThreadProcessId(owner, None) != self.pending.thread
            {
                return Ok(());
            }
            SetThreadDesktop(GetThreadDesktop(self.pending.thread)?)?;
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
        let result = self.dialog(owner, invalid);
        // SAFETY: balance this thread's successful initialization after dialog teardown.
        unsafe { CoUninitialize() };
        result
    }

    fn dialog(&self, owner: HWND, invalid: Option<&str>) -> windows::core::Result<()> {
        let zh = anyremote_debug_client::ui_locale().is_zh();
        let name = label(&self.pending.grant.title);
        let (title, content, details) = if let Some(message) = invalid {
            (
                if zh {
                    "无法发送这些文件"
                } else {
                    "Unable to send these files"
                }
                .into(),
                message.to_owned(),
                None,
            )
        } else {
            let files = self.files.borrow();
            let files = files.as_ref().unwrap();
            let first = files[0]
                .file_name()
                .and_then(|s| s.to_str())
                .map(label)
                .unwrap_or_default();
            let (heading_str, content_str) = if zh {
                let selection = if files.len() == 1 && !first.is_empty() {
                    format!("“{first}”")
                } else {
                    format!("{} 个项目", files.len())
                };
                (
                    format!("将{selection}发送到远端窗口？"),
                    format!(
                        "目标窗口为“{name}”。资源管理器目录视图将直接放入，同时会放入远端剪贴板供粘贴。"
                    ),
                )
            } else {
                let selection = if files.len() == 1 && !first.is_empty() {
                    format!("\"{first}\"")
                } else {
                    format!("{} items", files.len())
                };
                (
                    format!("Send {selection} to the remote window?"),
                    format!(
                        "Target window: \"{name}\". Explorer folder views receive the drop directly; files are also placed on the remote clipboard."
                    ),
                )
            };
            (
                heading_str,
                content_str,
                Some(
                    files
                        .iter()
                        .map(|f| label(&f.to_string_lossy()))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
            )
        };
        let heading: Vec<_> = title.encode_utf16().chain(Some(0)).collect();
        let text: Vec<_> = content.encode_utf16().chain(Some(0)).collect();
        let details = details.map(|s| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>());
        let button = TASKDIALOG_BUTTON {
            nButtonID: SEND,
            pszButtonText: if zh { w!("发送") } else { w!("Send") },
        };
        let config = TASKDIALOGCONFIG {
            cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
            hwndParent: owner,
            dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW,
            dwCommonButtons: if invalid.is_some() {
                TDCBF_CLOSE_BUTTON
            } else {
                TDCBF_CANCEL_BUTTON
            },
            pszWindowTitle: if zh {
                w!("AnyRemote · 文件传输")
            } else {
                w!("AnyRemote · File Transfer")
            },
            pszMainInstruction: PCWSTR(heading.as_ptr()),
            pszContent: PCWSTR(text.as_ptr()),
            pszExpandedInformation: details
                .as_ref()
                .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            pszCollapsedControlText: if zh {
                w!("查看文件")
            } else {
                w!("Show files")
            },
            pszExpandedControlText: if zh {
                w!("收起文件列表")
            } else {
                w!("Hide files")
            },
            cButtons: u32::from(invalid.is_none()),
            pButtons: &button,
            nDefaultButton: if invalid.is_some() {
                IDCLOSE.0
            } else {
                IDCANCEL.0
            },
            pfCallback: Some(notification),
            lpCallbackData: self as *const _ as isize,
            ..Default::default()
        };
        // SAFETY: strings, callback context and button remain alive for the
        // complete synchronous dialog on this dedicated UI thread.
        unsafe { TaskDialogIndirect(&config, None, None, None) }
    }

    fn send(&self) -> Result<(), String> {
        let files = self.files.take().ok_or("文件选择已失效。")?;
        let runtime = self.observer.runtime.upgrade().ok_or("连接已关闭。")?;
        let completed = {
            let runtime = runtime.lock().unwrap();
            let mut state = self.observer.observed.lock().unwrap();
            if !state.file_drop.owns(&self.pending) {
                return Err("映射窗口的剪贴板授权已结束。".into());
            }
            let grant = &self.pending.grant;
            let completed = super::super::exchange::begin(
                &mut state,
                &runtime,
                grant.key.connection,
                grant.attachment,
                None,
                EmbeddedExchange::DropFiles {
                    paths: files,
                    client_point: self.pending.drop_client_point,
                },
            )?;
            self.operation.set(state.transfer.as_ref().map(|t| t.id));
            completed
        };
        let prompt = self.pending.clone();
        tauri::async_runtime::spawn(async move {
            let result = completed
                .await
                .unwrap_or_else(|_| Err("映射已结束。".into()));
            prompt.complete(result);
        });
        Ok(())
    }
    fn cancel(&self, id: u64) -> Result<(), String> {
        if let Some(runtime) = self.observer.runtime.upgrade() {
            let runtime = runtime.lock().unwrap();
            let state = self.observer.observed.lock().unwrap();
            let grant = &self.pending.grant;
            if state.file_drop.owns(&self.pending)
                && state.transfer.as_ref().is_some_and(|t| t.id == id)
                && let Some(client) = &runtime.client
            {
                client
                    .cancel_exchange(id, grant.key.connection, grant.attachment)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}

fn text(hwnd: HWND, element: TASKDIALOG_ELEMENTS, text: PCWSTR) {
    // SAFETY: synchronous update with a terminated string on the dialog thread.
    unsafe {
        SendMessageW(
            hwnd,
            TDM_SET_ELEMENT_TEXT.0 as u32,
            Some(WPARAM(element.0 as usize)),
            Some(LPARAM(text.0 as isize)),
        );
    }
}

unsafe extern "system" fn notification(
    hwnd: HWND,
    message: TASKDIALOG_NOTIFICATIONS,
    word: WPARAM,
    _: LPARAM,
    data: isize,
) -> HRESULT {
    // SAFETY: TaskDialogIndirect retains a borrowed Dialog for the entire modal call.
    let dialog = unsafe { &*(data as *const Dialog) };
    match message {
        TDN_CREATED => {
            // SAFETY: this HWND belongs to the same dedicated dialog thread.
            if !unsafe { SetWindowSubclass(hwnd, Some(proc), SUBCLASS, data as usize) }.as_bool() {
                dialog.pending.close();
                // SAFETY: close this newly created dialog without waiting for user input.
                unsafe {
                    let _ = PostMessageW(
                        Some(hwnd),
                        TDM_CLICK_BUTTON.0 as u32,
                        WPARAM(IDCANCEL.0 as usize),
                        LPARAM(0),
                    );
                }
            } else {
                let mut status = dialog.pending.status.lock().unwrap();
                status.hwnd = Some(hwnd.0 as isize);
                if status.revoked {
                    status.wake();
                }
            }
        }
        TDN_DESTROYED => {
            dialog.pending.status.lock().unwrap().hwnd = None;
        }
        TDN_BUTTON_CLICKED if !dialog.pending.status.lock().unwrap().revoked => {
            if word.0 == SEND as usize {
                if dialog.files.borrow().is_none() {
                    return S_FALSE;
                }
                // SAFETY: only this prompt's Send button is disabled.
                unsafe {
                    SendMessageW(
                        hwnd,
                        TDM_ENABLE_BUTTON.0 as u32,
                        Some(WPARAM(SEND as usize)),
                        Some(LPARAM(0)),
                    );
                }
                let zh = anyremote_debug_client::ui_locale().is_zh();
                text(
                    hwnd,
                    TDE_MAIN_INSTRUCTION,
                    if zh {
                        w!("正在发送到远端剪贴板…")
                    } else {
                        w!("Sending to remote clipboard…")
                    },
                );
                text(
                    hwnd,
                    TDE_CONTENT,
                    if zh {
                        w!("传输期间可以取消。")
                    } else {
                        w!("You can cancel while the transfer is in progress.")
                    },
                );
                if let Err(error) = dialog.send() {
                    dialog.pending.complete(Err(error));
                }
                return S_FALSE;
            }
            if let Some(id) = dialog.operation.get() {
                if !dialog.cancelling.replace(true) {
                    let zh = anyremote_debug_client::ui_locale().is_zh();
                    text(
                        hwnd,
                        TDE_MAIN_INSTRUCTION,
                        if zh {
                            w!("正在取消传输…")
                        } else {
                            w!("Cancelling transfer…")
                        },
                    );
                    if let Err(error) = dialog.cancel(id) {
                        diagnostic!("Cannot request cancellation of file transfer: {error}");
                        dialog.cancelling.set(false);
                        text(
                            hwnd,
                            TDE_MAIN_INSTRUCTION,
                            if zh {
                                w!("仍在等待传输结果")
                            } else {
                                w!("Still waiting for transfer status")
                            },
                        );
                        text(
                            hwnd,
                            TDE_CONTENT,
                            if zh {
                                w!("取消请求暂未送达，可以重试。")
                            } else {
                                w!("Cancellation request did not arrive; you can retry.")
                            },
                        );
                    }
                }
                return S_FALSE;
            }
        }
        _ => {}
    }
    S_OK
}

unsafe extern "system" fn proc(
    hwnd: HWND,
    msg: u32,
    word: WPARAM,
    long: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    if msg == RESULT {
        // SAFETY: this subclass exists only while TaskDialogIndirect borrows Dialog.
        let dialog = unsafe { &*(data as *const Dialog) };
        let (revoked, result) = {
            let mut status = dialog.pending.status.lock().unwrap();
            (status.revoked, status.completed.take())
        };
        if revoked || result.is_some() {
            dialog.operation.set(None);
            if !revoked
                && let Some(Err(error)) = result
                && !dialog.cancelling.get()
            {
                diagnostic!("Mapped file transfer did not complete: {error}");
                let zh = anyremote_debug_client::ui_locale().is_zh();
                let page = TASKDIALOGCONFIG {
                    cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
                    hwndParent: HWND(dialog.pending.owner as *mut _),
                    dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
                    dwCommonButtons: TDCBF_CLOSE_BUTTON,
                    pszWindowTitle: if zh {
                        w!("AnyRemote · 文件传输")
                    } else {
                        w!("AnyRemote · File Transfer")
                    },
                    pszMainInstruction: if zh {
                        w!("未能确认传输完成")
                    } else {
                        w!("Could not confirm transfer completion")
                    },
                    pszContent: if zh {
                        w!("请检查选择的是普通本地文件，以及远端剪贴板和连接状态。")
                    } else {
                        w!(
                            "Check that standard local files were selected and that the remote clipboard and connection are available."
                        )
                    },
                    nDefaultButton: IDCLOSE.0,
                    pfCallback: Some(notification),
                    lpCallbackData: data as isize,
                    ..Default::default()
                };
                // SAFETY: the dialog consumes this page synchronously; only its
                // static strings and the original dialog-long callback are retained.
                unsafe {
                    SendMessageW(
                        hwnd,
                        TDM_NAVIGATE_PAGE.0 as u32,
                        None,
                        Some(LPARAM(&page as *const _ as isize)),
                    );
                }
            } else {
                // SAFETY: notification sees the completed or revoked state.
                unsafe {
                    SendMessageW(hwnd, WM_CLOSE, None, None);
                }
            }
        }
        return LRESULT(0);
    }
    if msg == WM_NCDESTROY {
        // SAFETY: close the worker's PostMessage route before Windows can reuse
        // this HWND, while the synchronous task dialog still owns the context.
        unsafe {
            let dialog = &*(data as *const Dialog);
            dialog.pending.status.lock().unwrap().hwnd = None;
            let _ = RemoveWindowSubclass(hwnd, Some(proc), SUBCLASS);
        }
    }
    // SAFETY: continue the initialized task dialog's normal message processing.
    unsafe { DefSubclassProc(hwnd, msg, word, long) }
}
