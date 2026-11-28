#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// The launcher outlives its parent process. A closed diagnostic pipe must
// never unwind through an Explorer or User32 callback.
macro_rules! diagnostic {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

mod host;
mod icons;
mod launcher;
mod model;
#[cfg(windows)]
mod preview_bitmap;
#[cfg(windows)]
mod profile_commands;
#[cfg(windows)]
mod profiles;
#[cfg(windows)]
mod remote;
mod shell;
#[cfg(windows)]
mod task_view;

use tauri::Manager;

const BACKGROUND_ARG: &str = "--background";

fn main() {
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
                if !args.iter().any(|arg| arg == BACKGROUND_ARG) {
                    launcher::show_or_report(app);
                }
            }))
            .manage(host)
            .setup(move |app| {
                let window = app
                    .get_webview_window("main")
                    .ok_or("Missing main window")?;
                shell::initialize_library(&window)?;
                launcher::initialize(app.handle(), &window)?;
                #[cfg(windows)]
                {
                    let config_dir = app.path().app_config_dir()?;
                    app.manage(std::sync::Arc::new(task_view::TaskView::new(
                        config_dir.clone(),
                    )));
                    let profiles = profile_commands::Profiles::new(config_dir);
                    profiles.initialize(app.handle());
                    app.manage(profiles);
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
                host::cancel_exchange,
                host::close_mapped_window,
                host::control_media,
                host::set_window_progress,
                host::show_library,
                host::dismiss_launcher,
                launcher::set_launcher_page,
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
            ])
            .build(tauri::generate_context!())?
            .run(|app, event| {
                if matches!(event, tauri::RunEvent::Exit) {
                    #[cfg(windows)]
                    app.state::<host::Host>().shutdown();
                    launcher::shutdown(app);
                }
            });
        Ok(())
    })();
    if let Err(error) = result {
        diagnostic!("AnyRemote could not start: {error}");
        std::process::exit(1);
    }
}
