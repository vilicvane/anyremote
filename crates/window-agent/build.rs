fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // The injected DLL must declare its own dependency: the target APP can
        // legitimately use comctl32 v5, which has no named GetWindowSubclass.
        // Resource 2 creates the DLL's isolated loader activation context.
        let manifest = format!(
            "/MANIFESTINPUT:{}/windows.manifest",
            std::env::var("CARGO_MANIFEST_DIR").unwrap()
        );
        println!("cargo:rustc-link-arg-cdylib=/MANIFEST:EMBED,ID=2");
        println!("cargo:rustc-link-arg-cdylib={manifest}");
        println!("cargo:rerun-if-changed=windows.manifest");
    }
}
