mod observe;
mod state;

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{fs::OpenOptions, io::Write, path::Path, sync::OnceLock};
use windows::{
    Win32::{
        Storage::EnhancedStorage::*,
        System::Com::{StructuredStorage::*, *},
        UI::{
            Shell::{Common::*, PropertiesSystem::*, *},
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Interface, PCWSTR},
};

static LOG: OnceLock<String> = OnceLock::new();
pub fn record(value: Value) {
    if let Some(path) = LOG.get() {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("fixture log");
        writeln!(file, "{}", value).expect("fixture log write");
    }
}
fn wide(value: &str) -> HSTRING {
    HSTRING::from(value)
}
fn text(buffer: &[u16]) -> String {
    String::from_utf16_lossy(&buffer[..buffer.iter().position(|v| *v == 0).unwrap_or(buffer.len())])
}

unsafe fn snapshot(array: &IObjectArray) -> Result<Vec<Value>> {
    unsafe {
        let mut result = Vec::new();
        for index in 0..array.GetCount()? {
            let object: windows::core::IUnknown = array.GetAt(index)?;
            if let Ok(link) = object.cast::<IShellLinkW>() {
                let mut path = [0u16; 32768];
                let mut args = [0u16; 32768];
                let mut description = [0u16; 1024];
                let mut workdir = [0u16; 32768];
                let mut icon = [0u16; 32768];
                let mut icon_index = 0;
                link.GetPath(&mut path, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
                link.GetArguments(&mut args)?;
                link.GetDescription(&mut description)?;
                link.GetWorkingDirectory(&mut workdir)?;
                link.GetIconLocation(&mut icon, &mut icon_index)?;
                let properties: IPropertyStore = link.cast()?;
                let title = properties.GetValue(&PKEY_Title)?;
                let separator = properties.GetValue(&PKEY_AppUserModel_IsDestListSeparator)?;
                result.push(json!({"kind":"link","index":index,"path":text(&path),"arguments":text(&args),
                    "description":text(&description),"working_directory":text(&workdir),"icon_path":text(&icon),
                    "icon_index":icon_index,"show":link.GetShowCmd()?.0,"title":title.to_string(),
                    "separator":bool::try_from(&separator).unwrap_or(false)}));
            } else if let Ok(item) = object.cast::<IShellItem>() {
                let name = item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING)?;
                let value = name.to_string()?;
                CoTaskMemFree(Some(name.0.cast()));
                result.push(json!({"kind":"item","index":index,"parsing_name":value}));
            } else {
                result.push(json!({"kind":"unknown","index":index}));
            }
        }
        Ok(result)
    }
}

unsafe fn link(out: &str, app: &str, token: &str, title: &str) -> Result<IShellLinkW> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let exe = std::env::current_exe()?.to_string_lossy().into_owned();
        link.SetPath(&wide(&exe))?;
        link.SetArguments(&wide(&format!("task \"{out}\" {token}")))?;
        link.SetDescription(&wide(&format!("Remote command {token}")))?;
        link.SetWorkingDirectory(&wide(out))?;
        link.SetIconLocation(
            &wide("C:\\Windows\\System32\\shell32.dll"),
            if token == "alpha" { 1 } else { 2 },
        )?;
        link.SetShowCmd(SW_HIDE)?;
        let properties: IPropertyStore = link.cast()?;
        properties.SetValue(&PKEY_Title, &PROPVARIANT::from(title))?;
        properties.SetValue(&PKEY_AppUserModel_ID, &PROPVARIANT::from(app))?;
        properties.Commit()?;
        Ok(link)
    }
}
unsafe fn collection(links: &[IShellLinkW]) -> Result<IObjectArray> {
    unsafe {
        let c: IObjectCollection =
            CoCreateInstance(&EnumerableObjectCollection, None, CLSCTX_INPROC_SERVER)?;
        for link in links {
            c.AddObject(link)?;
        }
        Ok(c.cast()?)
    }
}
unsafe fn publish(
    list: &ICustomDestinationList,
    out: &str,
    app: &str,
    version: u32,
    abort: bool,
) -> Result<()> {
    unsafe {
        list.SetAppID(&wide(app))?;
        let mut slots = 0;
        let removed: IObjectArray = list.BeginList(&mut slots)?;
        record(json!({"kind":"fixture_begin","slots":slots,"removed":snapshot(&removed)?}));
        let alpha = link(out, app, "alpha", &format!("打开 Alpha v{version}"))?;
        let beta = link(out, app, "beta", &format!("打开 Beta v{version}"))?;
        let destinations = collection(&[beta.clone(), alpha.clone()])?;
        let result = list.AppendCategory(&wide("实验文档"), &destinations);
        record(
            json!({"kind":"fixture_category","version":version,"hr":result.as_ref().err().map_or(0,|e|e.code().0)}),
        );
        result?;
        let separator: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let prop: IPropertyStore = separator.cast()?;
        prop.SetValue(
            &PKEY_AppUserModel_IsDestListSeparator,
            &PROPVARIANT::from(true),
        )?;
        prop.Commit()?;
        list.AddUserTasks(&collection(&[alpha.clone(), separator, beta.clone()])?)?;
        list.AppendKnownCategory(KDC_RECENT)?;
        if abort {
            list.AbortList()?;
        } else {
            list.CommitList()?;
        }
        record(json!({"kind":"fixture_finish","version":version,"aborted":abort}));
        if !abort {
            for (token, item) in [("alpha", alpha), ("beta", beta)] {
                let persist: IPersistFile = item.cast()?;
                persist.Save(&wide(&format!("{out}\\{token}.lnk")), true)?;
                // windows-rs maps the non-UNICODE typedef to A. QI obtains that exact interface.
                let ansi: IShellLinkA = item.cast()?;
                let app_w = wide(app);
                let raw = SHARDAPPIDINFOLINK {
                    psl: std::mem::ManuallyDrop::new(Some(ansi)),
                    pszAppID: PCWSTR(app_w.as_ptr()),
                };
                SHAddToRecentDocs(
                    SHARD_APPIDINFOLINK.0 as u32,
                    Some((&raw as *const SHARDAPPIDINFOLINK).cast()),
                );
                let mut owned = std::ptr::addr_of!(raw.psl).read_unaligned();
                std::mem::ManuallyDrop::drop(&mut owned);
            }
        }
        Ok(())
    }
}
unsafe fn query(app: &str) -> Result<Value> {
    unsafe {
        let lists: IApplicationDocumentLists =
            CoCreateInstance(&ApplicationDocumentLists, None, CLSCTX_INPROC_SERVER)?;
        lists.SetAppID(&wide(app))?;
        let mut output = serde_json::Map::new();
        for (name, kind) in [("recent", ADLT_RECENT), ("frequent", ADLT_FREQUENT)] {
            let items: IObjectArray = lists.GetList(kind, 100)?;
            output.insert(name.to_owned(), json!(snapshot(&items)?));
        }
        Ok(Value::Object(output))
    }
}
fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    ensure!(
        std::env::var("COMPUTERNAME").unwrap_or_default() == "ANYREMOTE-LAB",
        "dedicated VM only"
    );
    ensure!(
        args.len() >= 3,
        "case|query|execute|task|cleanup OUT [APPID] [late]"
    );
    let command = &args[1];
    let out = &args[2];
    std::fs::create_dir_all(out)?;
    if command == "task" {
        ensure!(
            args.get(3).is_some_and(|v| v == "alpha" || v == "beta"),
            "owned command only"
        );
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(Path::new(out).join("executed.jsonl"))?;
        writeln!(
            file,
            "{}",
            json!({"token":args[3],"pid":std::process::id(),"arguments":args,"working_directory":std::env::current_dir()?})
        )?;
        return Ok(());
    }
    unsafe {
        if command.starts_with("winrt") {
            windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
            )?;
        } else {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        }
    }
    let app = args
        .get(3)
        .ok_or_else(|| anyhow::anyhow!("missing app id/token"))?;
    unsafe {
        match command.as_str() {
            "winrt" | "winrt-publish" | "winrt-clear" => {
                SetCurrentProcessExplicitAppUserModelID(&wide(app))?;
                let result = (|| -> windows::core::Result<Value> {
                    use windows::UI::StartScreen::JumpList;
                    let supported = JumpList::IsSupported()?;
                    let list = JumpList::LoadCurrentAsync()?.join()?;
                    let items = list.Items()?;
                    if command == "winrt-publish" {
                        items.Clear()?;
                        for token in ["alpha", "beta"] {
                            let item = windows::UI::StartScreen::JumpListItem::CreateWithArguments(
                                &wide(&format!("task \"{out}\" {token}")),
                                &wide(&format!("WinRT {token}")),
                            )?;
                            item.SetGroupName(&wide("WinRT fixture"))?;
                            items.Append(&item)?;
                        }
                        list.SaveAsync()?.join()?;
                    }
                    if command == "winrt-clear" {
                        items.Clear()?;
                        list.SaveAsync()?.join()?;
                    }
                    let mut captured = Vec::new();
                    for index in 0..items.Size()? {
                        let item = items.GetAt(index)?;
                        captured.push(json!({"title":item.DisplayName()?.to_string(),"arguments":item.Arguments()?.to_string(),"group":item.GroupName()?.to_string(),"description":item.Description()?.to_string()}));
                    }
                    Ok(
                        json!({"supported":supported,"items":captured,"system_group":list.SystemGroupKind()?.0}),
                    )
                })();
                let result = match result {
                    Ok(v) => v,
                    Err(e) => json!({"hr":e.code().0,"error":e.to_string()}),
                };
                std::fs::write(
                    format!("{out}\\winrt-query.json"),
                    serde_json::to_vec_pretty(&result)?,
                )?;
                println!("{result}");
            }
            "export" => {
                let source = std::fs::read_to_string(format!("{out}\\capture.jsonl"))?;
                let events = source
                    .lines()
                    .map(serde_json::from_str)
                    .collect::<std::result::Result<Vec<Value>, _>>()?;
                let snapshots = state::replay(events);
                let snapshot = snapshots
                    .get(app)
                    .ok_or_else(|| anyhow::anyhow!("no complete committed snapshot"))?;
                std::fs::write(
                    format!("{out}\\snapshot.json"),
                    serde_json::to_vec_pretty(snapshot)?,
                )?;
            }
            "case" => {
                LOG.set(format!("{out}\\capture.jsonl")).unwrap();
                SetCurrentProcessExplicitAppUserModelID(&wide(app))?;
                let list: ICustomDestinationList =
                    CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
                let late = args.get(4).is_some_and(|v| v == "late");
                if late {
                    publish(&list, out, app, 1, false)?;
                }
                observe::install(&list)?;
                record(json!({"kind":"installed","late":late,"pid":std::process::id()}));
                if late {
                    std::fs::write(
                        format!("{out}\\late-before-republish.json"),
                        serde_json::to_vec_pretty(&query(app)?)?,
                    )?;
                }
                publish(&list, out, app, 2, false)?;
                publish(&list, out, app, 999, true)?;
            }
            "query" => {
                let value = query(app)?;
                std::fs::write(
                    format!("{out}\\public-query.json"),
                    serde_json::to_vec_pretty(&value)?,
                )?;
                println!("{value}");
            }
            "recent" => {
                SetCurrentProcessExplicitAppUserModelID(&wide(app))?;
                let path = args
                    .get(4)
                    .ok_or_else(|| anyhow::anyhow!("missing document path"))?;
                let item: IShellItem = SHCreateItemFromParsingName(&wide(path), None)?;
                let app_w = wide(app);
                let raw = SHARDAPPIDINFO {
                    psi: std::mem::ManuallyDrop::new(Some(item)),
                    pszAppID: PCWSTR(app_w.as_ptr()),
                };
                SHAddToRecentDocs(
                    SHARD_APPIDINFO.0 as u32,
                    Some((&raw as *const SHARDAPPIDINFO).cast()),
                );
                let mut owned = std::ptr::addr_of!(raw.psi).read_unaligned();
                std::mem::ManuallyDrop::drop(&mut owned);
            }
            "execute" => {
                ensure!(app == "alpha" || app == "beta", "owned token only");
                let path = Path::new(out).join(format!("{app}.lnk"));
                let saved: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
                let persist: IPersistFile = saved.cast()?;
                persist.Load(&wide(&path.to_string_lossy()), STGM_READ)?;
                let captured = snapshot(&collection(&[saved])?)?;
                ensure!(
                    captured[0]["path"].as_str().is_some_and(|path| path
                        .eq_ignore_ascii_case(&std::env::current_exe().unwrap().to_string_lossy()))
                        && captured[0]["arguments"] == format!("task \"{out}\" {app}")
                        && captured[0]["working_directory"] == out.as_str(),
                    "saved link no longer matches the owned fixture binding"
                );
                let result = ShellExecuteW(
                    None,
                    PCWSTR::null(),
                    &wide(&path.to_string_lossy()),
                    PCWSTR::null(),
                    &wide(out),
                    SW_HIDE,
                );
                ensure!(result.0 as usize > 32, "ShellExecute failed: {:?}", result);
                println!("{}", json!({"token":app,"shell_execute":result.0 as usize}));
            }
            "cleanup" => {
                ensure!(
                    app.starts_with("AnyRemote.Lab.JumpList."),
                    "owned AppID only"
                );
                let list: ICustomDestinationList =
                    CoCreateInstance(&DestinationList, None, CLSCTX_INPROC_SERVER)?;
                list.DeleteList(&wide(app))?;
                let destinations: IApplicationDestinations =
                    CoCreateInstance(&ApplicationDestinations, None, CLSCTX_INPROC_SERVER)?;
                destinations.SetAppID(&wide(app))?;
                destinations.RemoveAllDestinations()?;
                println!("deleted {app}");
            }
            _ => anyhow::bail!("unknown command"),
        }
        if command.starts_with("winrt") {
            windows::Win32::System::WinRT::RoUninitialize();
        } else {
            CoUninitialize();
        }
    }
    Ok(())
}
