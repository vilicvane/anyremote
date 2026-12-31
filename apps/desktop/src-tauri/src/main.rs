#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// The launcher outlives its parent process. A closed diagnostic pipe must
// never unwind through an Explorer or User32 callback. Also tee to the rolling
// client log because `windows_subsystem = "windows"` discards stderr in release.
macro_rules! diagnostic {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let line = format!($($arg)*);
        crate::client_log::write_line(&line);
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }};
}

mod client_log;
#[cfg(windows)]
mod desktop_bar;
mod host;
mod icons;
mod launcher;
#[cfg(windows)]
mod local_server;
mod model;
#[cfg(windows)]
mod notification_bridge;
#[cfg(windows)]
mod preview_bitmap;
#[cfg(windows)]
mod profile_commands;
#[cfg(windows)]
mod profiles;
#[cfg(windows)]
mod remote;
mod settings;
mod shell;
#[cfg(windows)]
mod task_view;
#[cfg(windows)]
mod tray_bridge;
#[cfg(windows)]
mod tray_menu;
#[cfg(windows)]
mod window_layout_store;

use tauri::Manager;

const BACKGROUND_ARG: &str = "--background";

fn main() {
    client_log::init();
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        #[cfg(windows)]
        let directory = model::Directory::empty_remote();
        #[cfg(not(windows))]
        let directory = model::Directory::demo()?;
        let host = host::Host::new(directory);
        let builder = tauri::Builder::default();
        // Our surfaces receive window-bound pointer and keyboard messages. Tao's
        // optional raw-device registration can prevent the launcher's shortcut
        // hook from receiving Win+R while one of those surfaces is foreground.
        #[cfg(windows)]
        let builder = builder.device_event_filter(tauri::DeviceEventFilter::Always);
        builder
            .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
                #[cfg(windows)]
                if let Some(action) = shell::jumplist::parse_cli_action(&args) {
                    host::handle_shell_action(app, action);
                    return;
                }
                if !args.iter().any(|arg| arg == BACKGROUND_ARG) {
                    launcher::show_or_report(app);
                }
            }))
            .manage(host)
            .setup(move |app| {
                let config_dir = app.path().app_config_dir()?;
                let app_settings = settings::AppSettings::load(config_dir.clone());
                app.manage(app_settings);
                let window = app
                    .get_webview_window("main")
                    .ok_or("Missing main window")?;
                shell::initialize_library(&window)?;
                launcher::initialize(app.handle(), &window)?;
                #[cfg(windows)]
                {
                    app.manage(std::sync::Arc::new(task_view::TaskView::new(
                        config_dir.clone(),
                    )));
                    app.manage(std::sync::Arc::new(
                        window_layout_store::WindowLayoutStore::new(config_dir.clone()),
                    ));
                    let local_server = local_server::LocalServer::new(config_dir.clone());
                    app.manage(local_server);
                    app.state::<local_server::LocalServer>()
                        .initialize(app.handle());
                    let profiles = profile_commands::Profiles::new(config_dir);
                    profiles.initialize(app.handle());
                    app.manage(profiles);
                    desktop_bar::init(app.handle());
                    notification_bridge::init(app.handle());
                }
                #[cfg(windows)]
                if shell::jumplist::parse_cli_action(std::env::args().skip(1)).is_some() {
                    app.handle().exit(0);
                    return Ok(());
                }
                if !std::env::args_os().skip(1).any(|arg| arg == BACKGROUND_ARG) {
                    launcher::show(app.handle())?;
                }
                Ok(())
            })
            .invoke_handler(tauri::generate_handler![
                host::directory_snapshot,
                host::open_mapped_window,
                #[cfg(windows)]
                host::focus_presented_window,
                host::select_remote_display,
                host::run_remote_command,
                #[cfg(windows)]
                host::search_remote_applications,
                #[cfg(windows)]
                host::launch_remote_application,
                #[cfg(windows)]
                host::read_window_asset,
                #[cfg(windows)]
                host::exchange_clipboard,
                #[cfg(windows)]
                host::set_remote_microphone,
                #[cfg(windows)]
                host::set_remote_session_audio,
                #[cfg(windows)]
                host::set_remote_session_microphone,
                #[cfg(windows)]
                host::set_remote_window_auto_map_ignored,
                #[cfg(windows)]
                host::cancel_exchange,
                #[cfg(windows)]
                tray_bridge::set_remote_tray_icon_mapped,
                #[cfg(windows)]
                tray_bridge::activate_remote_tray_icon,
                host::close_mapped_window,
                host::control_media,
                host::set_window_progress,
                host::show_library,
                host::dismiss_launcher,
                launcher::set_launcher_page,
                launcher::set_shortcut_recording,
                launcher::is_launcher_visible,
                settings::get_app_settings,
                settings::set_app_settings,
                settings::list_local_microphones,
                #[cfg(windows)]
                launcher::is_uac_prompt_active,
                #[cfg(windows)]
                profile_commands::list_remote_profiles,
                #[cfg(windows)]
                profile_commands::save_remote_profile,
                #[cfg(windows)]
                profile_commands::remove_remote_profile,
                #[cfg(windows)]
                profile_commands::connect_remote_profile,
                #[cfg(windows)]
                profile_commands::disconnect_remote_profile,
                #[cfg(windows)]
                profile_commands::pick_remote_identity,
                #[cfg(windows)]
                profile_commands::pair_remote_profile,
                #[cfg(windows)]
                profile_commands::inspect_remote_identity,
                #[cfg(windows)]
                local_server::get_local_server_snapshot,
                #[cfg(windows)]
                local_server::save_local_server_config,
                #[cfg(windows)]
                local_server::generate_local_pairing_code,
                #[cfg(windows)]
                local_server::clear_local_pairing_code,
                #[cfg(windows)]
                local_server::export_local_pairing_bundle,
                #[cfg(windows)]
                local_server::revoke_local_authorized_client,
                #[cfg(windows)]
                local_server::disconnect_local_server_clients,
                #[cfg(windows)]
                local_server::control_local_server_session,
                #[cfg(windows)]
                local_server::setup_local_server_service,
                #[cfg(windows)]
                local_server::reset_local_server_service,
            ])
            .build(tauri::generate_context!())?
            .run(|app, event| {
                if matches!(event, tauri::RunEvent::Exit) {
                    #[cfg(windows)]
                    {
                        shell::shutdown_library();
                        shell::clear_jumplists();
                        tray_bridge::remove_all(app);
                        notification_bridge::remove_all();
                        app.state::<host::Host>().shutdown();
                        app.state::<local_server::LocalServer>().shutdown();
                    }
                    launcher::shutdown(app);
                }
            });
        Ok(())
    })();
    if let Err(error) = result {
        let detail = error.to_string();
        diagnostic!("AnyRemote could not start: {detail}");
        #[cfg(windows)]
        show_startup_error(&detail);
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn is_webview2_runtime_installed() -> bool {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows::core::{PCWSTR, w};

    const SUBKEYS: &[(HKEY, PCWSTR)] = &[
        (
            HKEY_LOCAL_MACHINE,
            w!(
                r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
            ),
        ),
        (
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"),
        ),
        (
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"),
        ),
    ];

    for &(root, subkey) in SUBKEYS {
        let mut buf = [0u16; 64];
        let mut bytes = size_of_val(&buf) as u32;
        // SAFETY: read-only bounded REG_SZ query into stack buffer.
        let status = unsafe {
            RegGetValueW(
                root,
                subkey,
                w!("pv"),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        if status.is_ok() {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let version = String::from_utf16_lossy(&buf[..len]);
            let trimmed = version.trim();
            if !trimmed.is_empty() && trimmed != "0.0.0.0" {
                return true;
            }
        }
    }
    false
}

#[cfg(windows)]
fn format_startup_error_message(
    detail: &str,
    webview2_missing: bool,
    log_path: Option<&std::path::Path>,
    zh: bool,
) -> (String, String) {
    let title = if zh {
        "AnyRemote 启动失败"
    } else {
        "AnyRemote Could Not Start"
    }
    .to_owned();

    let log_line = log_path.map(|path| {
        if zh {
            format!("\n\n日志文件：{}", path.display())
        } else {
            format!("\n\nLog file: {}", path.display())
        }
    });
    let log_suffix = log_line.as_deref().unwrap_or("");

    let body = if webview2_missing {
        if zh {
            format!(
                "未检测到 Microsoft Edge WebView2 Runtime，AnyRemote 无法启动。\n\n\
                 Windows 10（尤其是 LTSC 版本）默认可能不包含该运行库。请先安装 Microsoft Edge WebView2 Runtime 后重试：\n\
                 https://developer.microsoft.com/microsoft-edge/webview2/\n\n\
                 错误详情：{detail}{log_suffix}"
            )
        } else {
            format!(
                "Microsoft Edge WebView2 Runtime was not found, so AnyRemote could not start.\n\n\
                 Some Windows 10 editions (such as LTSC) do not include it by default. Please install Microsoft Edge WebView2 Runtime and try again:\n\
                 https://developer.microsoft.com/microsoft-edge/webview2/\n\n\
                 Details: {detail}{log_suffix}"
            )
        }
    } else if zh {
        format!("AnyRemote 启动失败。\n\n错误详情：{detail}{log_suffix}")
    } else {
        format!("AnyRemote could not start.\n\nDetails: {detail}{log_suffix}")
    };

    (title, body)
}

#[cfg(windows)]
fn show_startup_error(detail: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
    };
    use windows::core::PCWSTR;

    let webview2_missing =
        detail.to_ascii_lowercase().contains("webview2") || !is_webview2_runtime_installed();
    let log_path = client_log::log_path();
    let zh = anyremote_debug_client::ui_locale().is_zh();
    let (title, body) =
        format_startup_error_message(detail, webview2_missing, log_path.as_deref(), zh);

    let title_w: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let body_w: Vec<u16> = body.encode_utf16().chain(Some(0)).collect();
    // SAFETY: both strings are NUL-terminated UTF-16 buffers valid for MessageBoxW.
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(body_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

#[cfg(all(test, windows))]
mod startup_error_tests {
    use super::format_startup_error_message;
    use std::path::Path;

    #[test]
    fn startup_error_includes_webview2_guidance_when_missing() {
        let (title, body) = format_startup_error_message(
            "WebView2 error: 0x80070002",
            true,
            Some(Path::new(
                r"C:\Users\Test\AppData\Local\AnyRemote\logs\client.log",
            )),
            true,
        );
        assert!(title.contains("启动失败"));
        assert!(body.contains("WebView2 Runtime"));
        assert!(body.contains("https://developer.microsoft.com/microsoft-edge/webview2/"));
        assert!(body.contains("client.log"));
    }

    #[test]
    fn startup_error_reports_generic_detail_when_webview2_present() {
        let (title, body) = format_startup_error_message("init failed", false, None, false);
        assert_eq!(title, "AnyRemote Could Not Start");
        assert!(body.contains("init failed"));
        assert!(!body.contains("WebView2 Runtime"));
    }
}
