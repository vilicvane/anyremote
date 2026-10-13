//! Captured demonstration application icons share PNG sources with the frontend.
//! A connected backend will supply icon pixels instead of this fixture lookup.
pub fn application(id: &str) -> tauri::image::Image<'static> {
    match id {
        "code" => tauri::include_image!("../public/app-icons/code.png"),
        "edge" => tauri::include_image!("../public/app-icons/edge.png"),
        "music" => tauri::include_image!("../public/app-icons/music.png"),
        "terminal" => tauri::include_image!("../public/app-icons/terminal.png"),
        "files" => tauri::include_image!("../public/app-icons/files.png"),
        "design" => tauri::include_image!("../public/app-icons/design.png"),
        _ => tauri::include_image!("icons/128x128.png"),
    }
}
