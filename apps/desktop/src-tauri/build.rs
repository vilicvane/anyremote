fn main() {
    if std::env::var("PROFILE").as_deref() == Ok("release") && tauri_build::is_dev() {
        panic!(
            "Refusing to build a release anyremote-desktop binary in Tauri dev mode (devUrl 127.0.0.1:1420). \
             Use `pnpm run desktop:build` (or pass `--features tauri/custom-protocol` after building `../dist`)."
        );
    }
    tauri_build::build();
}
