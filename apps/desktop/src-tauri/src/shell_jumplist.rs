//! Manages Windows taskbar right-click menu (Jump List) tasks for mapped remote
//! windows and displays, grouped by their taskbar AppUserModelID (AUMID).
use crate::model::Directory;
use anyremote_debug_client::UiLocale;
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        mpsc::{self, Sender},
    },
};
use windows::{
    Win32::{
        Foundation::PROPERTYKEY,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize, StructuredStorage::PROPVARIANT,
        },
        UI::Shell::{
            Common::{IObjectArray, IObjectCollection},
            DestinationList, EnumerableObjectCollection, ICustomDestinationList, IShellLinkW,
            PropertiesSystem::IPropertyStore,
            ShellLink,
        },
    },
    core::{GUID, Interface, PCWSTR, Result},
};

const MAX_PER_WINDOW_TASKS: usize = 6;
const MAX_TITLE_CHARS: usize = 36;

/// System.Title (`{F29F85E0-4FF9-1068-AB91-08002B27B3D9}, 2`) for Jump List items.
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xF29F85E0_4FF9_1068_AB91_08002B27B3D9),
    pid: 2,
};

pub(crate) const UNMAP_WINDOW_ARG: &str = "--unmap-window";
pub(crate) const UNMAP_DISPLAY_ARG: &str = "--unmap-display";
pub(crate) const UNMAP_GROUP_ARG: &str = "--unmap-group";
pub(crate) const OPEN_LAUNCHER_ARG: &str = "--open-launcher";
pub(crate) const OPEN_REMOTE_DESKTOP_ARG: &str = "--open-remote-desktop";
pub(crate) const DISCONNECT_REMOTE_ARG: &str = "--disconnect-remote";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShellAction {
    UnmapWindow(String),
    UnmapDisplay(String),
    UnmapGroup(String),
    OpenLauncher(String),
    OpenRemoteDesktop(String),
    DisconnectRemote(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteAnchorEntry {
    backend_id: String,
    has_display: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UnmapTarget {
    Window(String),
    Display(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MappedEntry {
    aumid: String,
    target: UnmapTarget,
    title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct JumpTask {
    title: String,
    args: String,
    description: &'static str,
    show_icon: bool,
}

enum WorkerCommand {
    Update {
        aumid: String,
        tasks: Vec<JumpTask>,
    },
    ClearAll {
        aumids: Vec<String>,
        done: mpsc::SyncSender<()>,
    },
}

#[derive(Default)]
struct State {
    windows: BTreeMap<isize, MappedEntry>,
    remote_anchors: BTreeMap<String, RemoteAnchorEntry>,
    published: HashMap<String, Vec<JumpTask>>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static WORKER: OnceLock<Sender<WorkerCommand>> = OnceLock::new();

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn worker() -> &'static Sender<WorkerCommand> {
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<WorkerCommand>();
        let _ = std::thread::Builder::new()
            .name("anyremote-jumplist".into())
            .spawn(move || {
                // SAFETY: initialize dedicated STA apartment for Shell Jump List COM calls.
                let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                if hr.is_err() {
                    diagnostic!("Cannot initialize Jump List COM STA: {hr}");
                    return;
                }
                let exe = std::env::current_exe().ok();
                while let Ok(command) = rx.recv() {
                    match command {
                        WorkerCommand::Update { aumid, tasks } => {
                            if let Some(exe) = exe.as_deref()
                                && let Err(error) = apply_jumplist(exe, &aumid, &tasks)
                            {
                                diagnostic!("Cannot update taskbar Jump List for {aumid}: {error}");
                            }
                        }
                        WorkerCommand::ClearAll { aumids, done } => {
                            for aumid in aumids {
                                delete_jumplist(&aumid);
                            }
                            let _ = done.send(());
                        }
                    }
                }
                // SAFETY: matches CoInitializeEx on this thread.
                unsafe { CoUninitialize() };
            });
        tx
    })
}

pub(crate) fn parse_cli_action<I, S>(args: I) -> Option<ShellAction>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let flag = arg.as_ref();
        match flag {
            UNMAP_WINDOW_ARG => {
                let value = iter.next()?;
                let value = value.as_ref().trim();
                if !value.is_empty() {
                    return Some(ShellAction::UnmapWindow(value.to_owned()));
                }
                return None;
            }
            UNMAP_DISPLAY_ARG => {
                let value = iter.next()?;
                let value = value.as_ref().trim();
                if !value.is_empty() {
                    return Some(ShellAction::UnmapDisplay(value.to_owned()));
                }
                return None;
            }
            UNMAP_GROUP_ARG => {
                let value = iter.next()?;
                let value = value.as_ref().trim();
                if !value.is_empty() {
                    return Some(ShellAction::UnmapGroup(value.to_owned()));
                }
                return None;
            }
            OPEN_LAUNCHER_ARG => {
                let value = iter.next()?;
                let value = value.as_ref().trim();
                if !value.is_empty() {
                    return Some(ShellAction::OpenLauncher(value.to_owned()));
                }
                return None;
            }
            OPEN_REMOTE_DESKTOP_ARG => {
                let value = iter.next()?;
                let value = value.as_ref().trim();
                if !value.is_empty() {
                    return Some(ShellAction::OpenRemoteDesktop(value.to_owned()));
                }
                return None;
            }
            DISCONNECT_REMOTE_ARG => {
                let value = iter.next()?;
                let value = value.as_ref().trim();
                if !value.is_empty() {
                    return Some(ShellAction::DisconnectRemote(value.to_owned()));
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn register_mapped(hwnd: isize, aumid: String, target: UnmapTarget) {
    let updates = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        let mut dirty = Vec::new();
        if let Some(prev) = guard.windows.insert(
            hwnd,
            MappedEntry {
                aumid: aumid.clone(),
                target,
                title: None,
            },
        ) && prev.aumid != aumid
        {
            dirty.push(prev.aumid);
        }
        dirty.push(aumid);
        collect_dirty_updates(&mut guard, dirty)
    };
    dispatch_updates(updates);
}

pub(crate) fn unregister_hwnd(hwnd: isize) {
    let updates = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        let Some(removed) = guard.windows.remove(&hwnd) else {
            return;
        };
        collect_dirty_updates(&mut guard, vec![removed.aumid])
    };
    dispatch_updates(updates);
}

pub(crate) fn register_remote_anchor(aumid: String, backend_id: String, has_display: bool) {
    let updates = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        guard.remote_anchors.insert(
            aumid.clone(),
            RemoteAnchorEntry {
                backend_id,
                has_display,
            },
        );
        collect_dirty_updates(&mut guard, vec![aumid])
    };
    dispatch_updates(updates);
}

pub(crate) fn unregister_remote_anchor(aumid: &str) {
    let updates = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        if guard.remote_anchors.remove(aumid).is_none() {
            return;
        }
        collect_dirty_updates(&mut guard, vec![aumid.to_owned()])
    };
    dispatch_updates(updates);
}

pub(crate) fn sync_directory(directory: &Directory) {
    let updates = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        if guard.windows.is_empty() && guard.remote_anchors.is_empty() {
            return;
        }
        let mut dirty = Vec::new();
        for entry in guard.windows.values_mut() {
            let next_title = match &entry.target {
                UnmapTarget::Window(window_id) => directory
                    .windows
                    .iter()
                    .find(|w| w.id == *window_id)
                    .map(|w| w.title.clone()),
                UnmapTarget::Display(display_id) => directory
                    .displays
                    .iter()
                    .find(|d| d.id == *display_id)
                    .map(|d| d.name.clone()),
            };
            if next_title != entry.title {
                entry.title = next_title;
                if !dirty.contains(&entry.aumid) {
                    dirty.push(entry.aumid.clone());
                }
            }
        }
        for (aumid, anchor) in &mut guard.remote_anchors {
            let has_display = directory
                .displays
                .iter()
                .any(|d| d.backend_id == anchor.backend_id);
            if anchor.has_display != has_display {
                anchor.has_display = has_display;
                if !dirty.contains(aumid) {
                    dirty.push(aumid.clone());
                }
            }
        }
        collect_dirty_updates(&mut guard, dirty)
    };
    dispatch_updates(updates);
}

pub(crate) fn group_targets(aumid: &str) -> Vec<UnmapTarget> {
    let guard = state().lock().unwrap_or_else(|p| p.into_inner());
    guard
        .windows
        .values()
        .filter(|entry| entry.aumid == aumid)
        .map(|entry| entry.target.clone())
        .collect()
}

pub(crate) fn clear_all() {
    let aumids = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        guard.windows.clear();
        guard.remote_anchors.clear();
        guard
            .published
            .drain()
            .map(|(aumid, _)| aumid)
            .collect::<Vec<_>>()
    };
    if aumids.is_empty() {
        return;
    }
    let Some(tx) = WORKER.get() else {
        return;
    };
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    if tx
        .send(WorkerCommand::ClearAll {
            aumids,
            done: done_tx,
        })
        .is_ok()
    {
        let _ = done_rx.recv_timeout(std::time::Duration::from_millis(800));
    }
}

pub(crate) fn refresh_all() {
    let updates = {
        let mut guard = state().lock().unwrap_or_else(|p| p.into_inner());
        let mut dirty: Vec<String> = guard.remote_anchors.keys().cloned().collect();
        for entry in guard.windows.values() {
            if !dirty.contains(&entry.aumid) {
                dirty.push(entry.aumid.clone());
            }
        }
        collect_dirty_updates(&mut guard, dirty)
    };
    dispatch_updates(updates);
}

fn collect_dirty_updates(state: &mut State, dirty: Vec<String>) -> Vec<(String, Vec<JumpTask>)> {
    let mut updates = Vec::new();
    for aumid in dirty {
        let tasks = if let Some(anchor) = state.remote_anchors.get(&aumid) {
            build_remote_anchor_tasks(anchor)
        } else {
            let group: Vec<&MappedEntry> = state
                .windows
                .values()
                .filter(|entry| entry.aumid == aumid)
                .collect();
            build_tasks(&aumid, &group)
        };
        let unchanged = if tasks.is_empty() {
            !state.published.contains_key(&aumid)
        } else {
            state.published.get(&aumid) == Some(&tasks)
        };
        if unchanged {
            continue;
        }
        if tasks.is_empty() {
            state.published.remove(&aumid);
        } else {
            state.published.insert(aumid.clone(), tasks.clone());
        }
        updates.push((aumid, tasks));
    }
    updates
}

fn build_remote_anchor_tasks(anchor: &RemoteAnchorEntry) -> Vec<JumpTask> {
    build_remote_anchor_tasks_for_locale(anchor, anyremote_debug_client::ui_locale())
}

fn build_remote_anchor_tasks_for_locale(
    anchor: &RemoteAnchorEntry,
    locale: UiLocale,
) -> Vec<JumpTask> {
    let mut tasks = Vec::with_capacity(3);
    if anchor.has_display {
        let (title, description) = match locale {
            UiLocale::ZhCn => ("打开远端桌面", "在专属虚拟桌面中打开此远端的完整桌面"),
            UiLocale::En => (
                "Open Remote Desktop",
                "Open the full remote desktop in an exclusive virtual session",
            ),
        };
        tasks.push(JumpTask {
            title: title.into(),
            args: format!("{OPEN_REMOTE_DESKTOP_ARG} {}", anchor.backend_id),
            description,
            show_icon: true,
        });
    }
    let (launcher_title, launcher_desc, disconnect_title, disconnect_desc) = match locale {
        UiLocale::ZhCn => (
            "打开应用启动器",
            "唤起启动器并定位到此远端的窗口与应用列表",
            "断开连接",
            "断开与此远端的连接并关闭本机映射",
        ),
        UiLocale::En => (
            "Open Launcher",
            "Show the Launcher focused on this remote's windows and apps",
            "Disconnect",
            "Disconnect from this remote and close local mappings",
        ),
    };
    tasks.push(JumpTask {
        title: launcher_title.into(),
        args: format!("{OPEN_LAUNCHER_ARG} {}", anchor.backend_id),
        description: launcher_desc,
        show_icon: true,
    });
    tasks.push(JumpTask {
        title: disconnect_title.into(),
        args: format!("{DISCONNECT_REMOTE_ARG} {}", anchor.backend_id),
        description: disconnect_desc,
        show_icon: true,
    });
    tasks
}

fn dispatch_updates(updates: Vec<(String, Vec<JumpTask>)>) {
    if updates.is_empty() {
        return;
    }
    let tx = worker();
    for (aumid, tasks) in updates {
        let _ = tx.send(WorkerCommand::Update { aumid, tasks });
    }
}

fn build_tasks(aumid: &str, entries: &[&MappedEntry]) -> Vec<JumpTask> {
    build_tasks_for_locale(aumid, entries, anyremote_debug_client::ui_locale())
}

fn build_tasks_for_locale(
    aumid: &str,
    entries: &[&MappedEntry],
    locale: UiLocale,
) -> Vec<JumpTask> {
    if entries.is_empty() {
        return Vec::new();
    }
    if entries.len() == 1 {
        let entry = entries[0];
        let args = match &entry.target {
            UnmapTarget::Window(id) => format!("{UNMAP_WINDOW_ARG} {id}"),
            UnmapTarget::Display(id) => format!("{UNMAP_DISPLAY_ARG} {id}"),
        };
        let (title, description) = match (locale, &entry.target) {
            (UiLocale::ZhCn, UnmapTarget::Window(_)) => {
                ("取消映射", "仅关闭本机映射窗口，远端应用保持运行")
            }
            (UiLocale::ZhCn, UnmapTarget::Display(_)) => (
                "退出桌面",
                "关闭本机桌面视图并返回应用模式，远端会话保持运行",
            ),
            (UiLocale::En, UnmapTarget::Window(_)) => (
                "Unmap",
                "Close only this local mapped window while keeping the remote app running",
            ),
            (UiLocale::En, UnmapTarget::Display(_)) => (
                "Exit Desktop",
                "Close this local desktop view and return to app mode while keeping the remote session running",
            ),
        };
        return vec![JumpTask {
            title: title.into(),
            args,
            description,
            show_icon: false,
        }];
    }
    let mut tasks = Vec::with_capacity(entries.len().min(MAX_PER_WINDOW_TASKS) + 1);
    let (all_title, all_desc, single_prefix, single_desc, fallback_window) = match locale {
        UiLocale::ZhCn => (
            "取消映射全部窗口",
            "仅关闭此应用在本机的所有映射窗口，远端应用保持运行",
            "取消映射 · ",
            "仅关闭此本机映射窗口，远端应用保持运行",
            "窗口",
        ),
        UiLocale::En => (
            "Unmap All Windows",
            "Close all local mapped windows for this app while keeping it running remotely",
            "Unmap · ",
            "Close only this local mapped window while keeping the remote app running",
            "Window",
        ),
    };
    tasks.push(JumpTask {
        title: all_title.into(),
        args: format!("{UNMAP_GROUP_ARG} {aumid}"),
        description: all_desc,
        show_icon: false,
    });
    for (index, entry) in entries.iter().take(MAX_PER_WINDOW_TASKS).enumerate() {
        let args = match &entry.target {
            UnmapTarget::Window(id) => format!("{UNMAP_WINDOW_ARG} {id}"),
            UnmapTarget::Display(id) => format!("{UNMAP_DISPLAY_ARG} {id}"),
        };
        let label = entry
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_title(s, MAX_TITLE_CHARS))
            .unwrap_or_else(|| format!("{fallback_window} {}", index + 1));
        tasks.push(JumpTask {
            title: format!("{single_prefix}{label}"),
            args,
            description: single_desc,
            show_icon: false,
        });
    }
    tasks
}

fn truncate_title(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn delete_jumplist(aumid: &str) {
    let aumid_w = wide(aumid);
    // SAFETY: runs on STA thread with valid COM apartment and NUL-terminated UTF-16 AUMID.
    unsafe {
        if let Ok(list) = CoCreateInstance::<_, ICustomDestinationList>(
            &DestinationList,
            None,
            CLSCTX_INPROC_SERVER,
        ) {
            let _ = list.DeleteList(PCWSTR(aumid_w.as_ptr()));
        }
    }
}

/// Builds a valid 16x16 32bpp fully transparent Windows `.ico` binary so
/// Jump List tasks that should not show an AnyRemote glyph render cleanly
/// without falling back to `anyremote-desktop.exe`'s icon or a broken icon.
fn transparent_ico_bytes() -> Vec<u8> {
    const EDGE: u32 = 16;
    const XOR_LEN: u32 = EDGE * EDGE * 4; // 1024 bytes of 0x00 BGRA
    const AND_LEN: u32 = EDGE * 4; // 16 rows padded to 4-byte DWORD boundary
    const IMAGE_SIZE: u32 = 40 + XOR_LEN + AND_LEN; // BITMAPINFOHEADER + masks

    let mut out = Vec::with_capacity(22 + IMAGE_SIZE as usize);
    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    out.extend_from_slice(&1u16.to_le_bytes()); // count = 1
    // ICONDIRENTRY
    out.push(EDGE as u8); // width
    out.push(EDGE as u8); // height
    out.push(0); // color count
    out.push(0); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bit count
    out.extend_from_slice(&IMAGE_SIZE.to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes()); // offset
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(EDGE as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&((EDGE * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&(XOR_LEN + AND_LEN).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&[0u8; 16]); // pels/meter + clrUsed + clrImportant
    // XOR mask: fully transparent black
    out.resize(out.len() + XOR_LEN as usize, 0x00);
    // AND mask: all transparent
    out.resize(out.len() + AND_LEN as usize, 0xff);
    out
}

fn ensure_transparent_icon_path() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("AnyRemote");
        let _ = std::fs::create_dir_all(&base);
        let path = base.join("empty-jumplist-task.ico");
        let bytes = transparent_ico_bytes();
        let needs_write = std::fs::read(&path)
            .map(|existing| existing != bytes)
            .unwrap_or(true);
        if needs_write && std::fs::write(&path, &bytes).is_err() {
            return None;
        }
        Some(path)
    })
    .clone()
}

fn apply_jumplist(exe: &Path, aumid: &str, tasks: &[JumpTask]) -> Result<()> {
    if tasks.is_empty() {
        delete_jumplist(aumid);
        return Ok(());
    }
    let aumid_w = wide(aumid);
    let exe_w = wide(exe.as_os_str());
    let blank_ico_w = ensure_transparent_icon_path().map(|p| wide(p.as_os_str()));
    // SAFETY: runs on dedicated STA COM thread with valid UTF-16 parameters and COM interfaces.
    unsafe {
        let list: ICustomDestinationList =
            CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
        list.SetAppID(PCWSTR(aumid_w.as_ptr()))?;
        let mut min_slots = 0u32;
        let _removed: IObjectArray = list.BeginList(&mut min_slots)?;
        let collection: IObjectCollection =
            CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
        for task in tasks {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(PCWSTR(exe_w.as_ptr()))?;
            let args_w = wide(&task.args);
            link.SetArguments(PCWSTR(args_w.as_ptr()))?;
            let desc_w = wide(task.description);
            link.SetDescription(PCWSTR(desc_w.as_ptr()))?;
            if task.show_icon {
                link.SetIconLocation(PCWSTR(exe_w.as_ptr()), 0)?;
            } else if let Some(blank) = &blank_ico_w {
                link.SetIconLocation(PCWSTR(blank.as_ptr()), 0)?;
            }
            let store: IPropertyStore = link.cast()?;
            store.SetValue(&PKEY_TITLE, &PROPVARIANT::from(task.title.as_str()))?;
            store.Commit()?;
            collection.AddObject(&link)?;
        }
        let array: IObjectArray = collection.cast()?;
        list.AddUserTasks(&array)?;
        list.CommitList()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_action_parses_unmap_window_display_and_group_flags() {
        assert_eq!(
            parse_cli_action(["anyremote-desktop.exe", "--unmap-window", "r1-w-1-2-3"]),
            Some(ShellAction::UnmapWindow("r1-w-1-2-3".into()))
        );
        assert_eq!(
            parse_cli_action(["anyremote-desktop.exe", "--unmap-display", "r1-d-1-2-9"]),
            Some(ShellAction::UnmapDisplay("r1-d-1-2-9".into()))
        );
        assert_eq!(
            parse_cli_action([
                "anyremote-desktop.exe",
                "--unmap-group",
                "AnyRemote.App.abc"
            ]),
            Some(ShellAction::UnmapGroup("AnyRemote.App.abc".into()))
        );
        assert_eq!(
            parse_cli_action(["anyremote-desktop.exe", "--open-launcher", "backend-1"]),
            Some(ShellAction::OpenLauncher("backend-1".into()))
        );
        assert_eq!(
            parse_cli_action([
                "anyremote-desktop.exe",
                "--open-remote-desktop",
                "backend-1"
            ]),
            Some(ShellAction::OpenRemoteDesktop("backend-1".into()))
        );
        assert_eq!(
            parse_cli_action(["anyremote-desktop.exe", "--disconnect-remote", "backend-1"]),
            Some(ShellAction::DisconnectRemote("backend-1".into()))
        );
        assert_eq!(
            parse_cli_action(["anyremote-desktop.exe", "--background"]),
            None
        );
        assert_eq!(
            parse_cli_action(["anyremote-desktop.exe", "--unmap-window"]),
            None
        );
    }

    #[test]
    fn build_tasks_adapts_to_single_and_grouped_windows() {
        assert!(build_tasks_for_locale("AnyRemote.App.x", &[], UiLocale::ZhCn).is_empty());

        let one = MappedEntry {
            aumid: "AnyRemote.App.x".into(),
            target: UnmapTarget::Window("r1-w-1-1-10".into()),
            title: Some("Notepad".into()),
        };
        let single = build_tasks_for_locale("AnyRemote.App.x", &[&one], UiLocale::ZhCn);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].title, "取消映射");
        assert_eq!(single[0].args, "--unmap-window r1-w-1-1-10");
        assert!(!single[0].show_icon);

        let single_en = build_tasks_for_locale("AnyRemote.App.x", &[&one], UiLocale::En);
        assert_eq!(single_en[0].title, "Unmap");
        assert!(!single_en[0].show_icon);

        let two = MappedEntry {
            aumid: "AnyRemote.App.x".into(),
            target: UnmapTarget::Window("r1-w-1-1-11".into()),
            title: Some("非常长的中文文档窗口标题测试".repeat(4)),
        };
        let multi = build_tasks_for_locale("AnyRemote.App.x", &[&one, &two], UiLocale::ZhCn);
        assert_eq!(multi.len(), 3);
        assert_eq!(multi[0].title, "取消映射全部窗口");
        assert_eq!(multi[0].args, "--unmap-group AnyRemote.App.x");
        assert_eq!(multi[1].title, "取消映射 · Notepad");
        assert!(multi[2].title.starts_with("取消映射 · "));
        assert!(multi[2].title.ends_with('…'));
        assert!(multi.iter().all(|task| !task.show_icon));

        let multi_en = build_tasks_for_locale("AnyRemote.App.x", &[&one, &two], UiLocale::En);
        assert_eq!(multi_en[0].title, "Unmap All Windows");
        assert_eq!(multi_en[1].title, "Unmap · Notepad");
        assert!(multi_en.iter().all(|task| !task.show_icon));

        let ico = transparent_ico_bytes();
        assert_eq!(ico.len(), 1150);
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(ico[6], 16);
        assert_eq!(ico[7], 16);
    }
}
