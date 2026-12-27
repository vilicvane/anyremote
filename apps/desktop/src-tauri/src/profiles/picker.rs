use std::{
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
};
use tauri::WebviewWindow;
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
            FOS_NOCHANGEDIR, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FileOpenDialog,
            FileSaveDialog, IFileOpenDialog, IFileSaveDialog, SIGDN_FILESYSPATH,
        },
    },
    core::{HRESULT, PCWSTR, w},
};

pub(crate) async fn pick_identity_file(view: WebviewWindow) -> Result<Option<PathBuf>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let owner = view.clone();
    view.run_on_main_thread(move || {
        let result = owner
            .hwnd()
            .map_err(|_| "连接窗口已关闭。")
            .and_then(|hwnd| pick(hwnd).map_err(|_| "无法打开身份文件选择窗口。"));
        let _ = sender.send(result);
    })
    .map_err(|_| "无法打开身份文件选择窗口。")?;
    receiver
        .await
        .map_err(|_| "身份文件选择窗口已关闭。")?
        .map_err(str::to_owned)
}

pub(crate) async fn pick_icon_file(view: WebviewWindow) -> Result<Option<PathBuf>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let owner = view.clone();
    view.run_on_main_thread(move || {
        let result = owner
            .hwnd()
            .map_err(|_| "连接窗口已关闭。")
            .and_then(|hwnd| pick_icon(hwnd).map_err(|_| "无法打开图标选择窗口。"));
        let _ = sender.send(result);
    })
    .map_err(|_| "无法打开图标选择窗口。")?;
    receiver
        .await
        .map_err(|_| "图标选择窗口已关闭。")?
        .map_err(str::to_owned)
}

pub(crate) async fn save_pairing_bundle_file(
    view: WebviewWindow,
    default_file_name: String,
) -> Result<Option<PathBuf>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let owner = view.clone();
    view.run_on_main_thread(move || {
        let result = owner
            .hwnd()
            .map_err(|_| "管理窗口已关闭。")
            .and_then(|hwnd| {
                save_bundle(hwnd, &default_file_name).map_err(|_| "无法打开保存配对包窗口。")
            });
        let _ = sender.send(result);
    })
    .map_err(|_| "无法打开保存配对包窗口。")?;
    receiver
        .await
        .map_err(|_| "保存配对包窗口已关闭。")?
        .map_err(str::to_owned)
}

fn pick(owner: HWND) -> windows::core::Result<Option<PathBuf>> {
    // SAFETY: called on Tauri's COM STA, with its own WebviewWindow as dialog
    // owner. The Shell allocates the returned display name with CoTaskMemAlloc.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(w!("选择配对包或客户端身份文件"))?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_FORCEFILESYSTEM
                | FOS_FILEMUSTEXIST
                | FOS_NOCHANGEDIR
                | FOS_DONTADDTORECENT,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("AnyRemote 配对包或身份文件 (*.json)"),
            pszSpec: w!("*.json"),
        }])?;
        if let Err(error) = dialog.Show(Some(owner)) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error);
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path))
    }
}

fn pick_icon(owner: HWND) -> windows::core::Result<Option<PathBuf>> {
    // SAFETY: called on Tauri's COM STA with live WebviewWindow owner HWND.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(w!("选择远端自定义图标"))?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_FORCEFILESYSTEM
                | FOS_FILEMUSTEXIST
                | FOS_NOCHANGEDIR
                | FOS_DONTADDTORECENT,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("图片与图标 (*.png;*.ico;*.jpg;*.jpeg;*.webp)"),
            pszSpec: w!("*.png;*.ico;*.jpg;*.jpeg;*.webp"),
        }])?;
        if let Err(error) = dialog.Show(Some(owner)) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error);
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path))
    }
}

fn save_bundle(owner: HWND, default_file_name: &str) -> windows::core::Result<Option<PathBuf>> {
    let mut wide_name: Vec<u16> = OsString::from(default_file_name).encode_wide().collect();
    wide_name.push(0);
    // SAFETY: called on Tauri's COM STA with live WebviewWindow owner HWND.
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetTitle(w!("导出 AnyRemote 单文件配对包"))?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_OVERWRITEPROMPT
                | FOS_NOCHANGEDIR
                | FOS_DONTADDTORECENT,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("AnyRemote 配对包 (*.anyremote.json)"),
            pszSpec: w!("*.anyremote.json;*.json"),
        }])?;
        dialog.SetDefaultExtension(w!("anyremote.json"))?;
        dialog.SetFileName(PCWSTR(wide_name.as_ptr()))?;
        if let Err(error) = dialog.Show(Some(owner)) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error);
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path))
    }
}
