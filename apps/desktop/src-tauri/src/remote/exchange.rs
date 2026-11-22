use super::{Completion, Observation, RemoteSession, Runtime};
use anyremote_debug_client::EmbeddedExchange;
use serde::Deserialize;
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use tauri::WebviewWindow;
use tokio::sync::oneshot;
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::{
            FOS_ALLOWMULTISELECT, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
            FOS_NOCHANGEDIR, FOS_NODEREFERENCELINKS, FileOpenDialog, IFileOpenDialog,
            SIGDN_FILESYSPATH,
        },
    },
    core::{HRESULT, w},
};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ExchangeAction {
    PushClipboard,
    PullClipboard,
    SendFiles,
}

pub(super) struct Transfer {
    pub id: u64,
    pub done: Completion,
    operation: Option<String>,
}

pub(super) fn begin(
    state: &mut Observation,
    runtime: &Runtime,
    connection: u64,
    attachment: u64,
    operation: Option<String>,
    action: EmbeddedExchange,
) -> Result<oneshot::Receiver<Result<(), String>>, String> {
    let client = runtime.client.as_ref().ok_or("Windows Remote 未连接。")?;
    if state.transfer.is_some() {
        return Err("已有传输正在进行。".into());
    }
    state.next_id = state.next_id.checked_add(1).ok_or("操作标识已耗尽。")?;
    let id = state.next_id;
    let (done, completed) = oneshot::channel();
    client
        .exchange(id, connection, attachment, action)
        .map_err(|e| e.to_string())?;
    state.transfer = Some(Transfer {
        id,
        done,
        operation,
    });
    Ok(completed)
}

impl RemoteSession {
    fn exchange_scope(state: &super::Observation, token: &str) -> Result<(u64, u64), String> {
        if let Some((session, connection)) = state.connection
            && state.allowed
            && let Some(attachment) = state.exchange_attachment
            && token == format!("x-{session}-{connection}-{attachment}")
        {
            return Ok((connection, attachment));
        }
        Err("这个映射的剪贴板授权已结束。".into())
    }

    pub(crate) async fn exchange(
        &self,
        view: WebviewWindow,
        token: String,
        operation: String,
        action: ExchangeAction,
    ) -> Result<bool, String> {
        if operation.len() != 36
            || !operation
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return Err("无效的交换操作标识。".into());
        }
        // Check before showing the picker, then recheck the same attachment after it closes.
        Self::exchange_scope(&self.observer.observed.lock().unwrap(), &token)?;
        let action = match action {
            ExchangeAction::PushClipboard => EmbeddedExchange::PushClipboard,
            ExchangeAction::PullClipboard => EmbeddedExchange::PullClipboard,
            ExchangeAction::SendFiles => {
                let Some(files) = select_files(view).await? else {
                    return Ok(false);
                };
                EmbeddedExchange::SendFiles(files)
            }
        };
        let completed = {
            let runtime = self.runtime.lock().unwrap();
            let mut state = self.observer.observed.lock().unwrap();
            let (connection, attachment) = Self::exchange_scope(&state, &token)?;
            begin(
                &mut state,
                &runtime,
                connection,
                attachment,
                Some(operation),
                action,
            )?
        };
        completed.await.map_err(|_| "映射已结束，传输已停止。")??;
        Ok(true)
    }

    pub(crate) fn cancel_exchange(&self, token: &str, operation: &str) -> Result<(), String> {
        let runtime = self.runtime.lock().unwrap();
        let mut state = self.observer.observed.lock().unwrap();
        let (connection, attachment) = Self::exchange_scope(&state, token)?;
        let Some(transfer) = state
            .transfer
            .as_mut()
            .filter(|t| t.operation.as_deref() == Some(operation))
        else {
            return Ok(());
        };
        runtime
            .client
            .as_ref()
            .ok_or("Windows Remote 未连接。")?
            .cancel_exchange(transfer.id, connection, attachment)
            .map_err(|e| e.to_string())
    }
}

async fn select_files(view: WebviewWindow) -> Result<Option<Vec<PathBuf>>, String> {
    let (done, result) = oneshot::channel();
    let owner = view.clone();
    view.run_on_main_thread(move || {
        let files = owner.hwnd().map_err(|e| e.to_string()).and_then(pick);
        let _ = done.send(files);
    })
    .map_err(|e| e.to_string())?;
    result
        .await
        .map_err(|_| "文件选择窗口已关闭。".to_string())?
}

fn pick(owner: HWND) -> Result<Option<Vec<PathBuf>>, String> {
    fn dialog(owner: HWND) -> windows::core::Result<Option<Vec<PathBuf>>> {
        // SAFETY: Tauri's UI thread owns this HWND and COM STA; dialog interfaces
        // are used and released on it. Each returned path is freed with its allocator.
        unsafe {
            let picker: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            picker.SetOptions(
                picker.GetOptions()?
                    | FOS_ALLOWMULTISELECT
                    | FOS_FORCEFILESYSTEM
                    | FOS_FILEMUSTEXIST
                    | FOS_NOCHANGEDIR
                    | FOS_DONTADDTORECENT
                    | FOS_NODEREFERENCELINKS,
            )?;
            picker.SetTitle(w!("选择发送到远端剪贴板的文件"))?;
            if let Err(error) = picker.Show(Some(owner)) {
                if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                    return Ok(None);
                }
                return Err(error);
            }
            let items = picker.GetResults()?;
            let count = items.GetCount()?;
            if count > 16 {
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_INVALIDARG,
                    "一次最多选择 16 个文件。",
                ));
            }
            let mut selected = Vec::with_capacity(count as usize);
            for index in 0..count {
                let path = items.GetItemAt(index)?.GetDisplayName(SIGDN_FILESYSPATH)?;
                selected.push(PathBuf::from(OsString::from_wide(path.as_wide())));
                CoTaskMemFree(Some(path.0.cast()));
            }
            Ok(Some(selected))
        }
    }
    dialog(owner).map_err(|e| e.to_string())
}
