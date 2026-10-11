#![windows_subsystem = "windows"]
fn main() {
    if let Err(e) = anyremote_taskbar_tabs_probe::app::run(None) {
        anyremote_taskbar_tabs_probe::log(
            serde_json::json!({"kind":"fatal","error":e.to_string()}),
        );
    }
}
