//! Demonstration icons share SVG sources with the frontend. The backend adapter
//! will eventually supply the remote application's icon rather than these assets.
pub fn application(kind: &str) -> tauri::image::Image<'static> {
    match kind {
        "editor" => tauri::include_image!("icons/apps/editor/64x64.png"),
        "browser" => tauri::include_image!("icons/apps/browser/64x64.png"),
        "music" => tauri::include_image!("icons/apps/music/64x64.png"),
        "terminal" => tauri::include_image!("icons/apps/terminal/64x64.png"),
        "files" => tauri::include_image!("icons/apps/files/64x64.png"),
        "design" => tauri::include_image!("icons/apps/design/64x64.png"),
        _ => tauri::include_image!("icons/128x128.png"),
    }
}
