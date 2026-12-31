//! Compiles the C++ COM interop guard that catches Windows 10's leaked
//! `0xE06D7363` exception from `IGraphicsCaptureItemInterop::CreateForWindow`.

fn main() {
    println!("cargo:rerun-if-changed=src/interop_guard.cpp");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        cc::Build::new()
            .cpp(true)
            .file("src/interop_guard.cpp")
            .compile("anyremote_wgc_interop_guard");
    }
}
