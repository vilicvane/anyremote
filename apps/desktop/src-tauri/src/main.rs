#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod host;
mod icons;
mod launcher;
mod model;
#[cfg(windows)]
mod preview_bitmap;
mod shell;

use tauri::Manager;

fn main() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let host = host::Host::new()?;
        tauri::Builder::default()
            .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
                launcher::show_or_report(app);
            }))
            .manage(host)
            .setup(|app| {
                let window = app
                    .get_webview_window("main")
                    .ok_or("Missing main window")?;
                shell::initialize_library(&window)?;
                launcher::initialize(app.handle(), &window)?;
                launcher::show(app.handle())?;
                Ok(())
            })
            .invoke_handler(tauri::generate_handler![
                host::directory_snapshot,
                host::open_mapped_window,
                host::close_mapped_window,
                host::control_media,
                host::set_window_progress,
                host::show_library,
                host::dismiss_launcher,
            ])
            .build(tauri::generate_context!())?
            .run(|app, event| {
                if matches!(event, tauri::RunEvent::Exit) {
                    launcher::shutdown(app);
                }
            });
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("AnyRemote could not start: {error}");
        std::process::exit(1);
    }
}
