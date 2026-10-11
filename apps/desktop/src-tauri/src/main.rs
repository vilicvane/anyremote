#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod host;
mod icons;
mod model;
#[cfg(windows)]
mod preview_bitmap;
mod shell;

use tauri::Manager;

fn main() {
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let host = host::Host::new()?;
        tauri::Builder::default()
            .manage(host)
            .setup(|app| {
                let window = app
                    .get_webview_window("main")
                    .ok_or("Missing main window")?;
                shell::initialize_library(&window)?;
                window.show()?;
                Ok(())
            })
            .invoke_handler(tauri::generate_handler![
                host::directory_snapshot,
                host::open_mapped_window,
                host::close_mapped_window,
                host::control_media,
                host::set_window_progress,
                host::show_library,
            ])
            .run(tauri::generate_context!())?;
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("AnyRemote could not start: {error}");
        std::process::exit(1);
    }
}
