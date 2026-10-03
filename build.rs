fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let manifest = format!(
            "/MANIFESTINPUT:{}/windows.manifest",
            std::env::var("CARGO_MANIFEST_DIR").unwrap()
        );
        for target in ["bins", "examples"] {
            println!("cargo:rustc-link-arg-{target}=/MANIFEST:EMBED");
            println!("cargo:rustc-link-arg-{target}={manifest}");
        }
        println!("cargo:rerun-if-changed=windows.manifest");
    }
}
