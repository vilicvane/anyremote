//! Configure the private dynamically loaded COM DLL's MSVC linker flags.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ENV");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Rust generates the cdylib export definition without COM's PRIVATE
        // import-library qualifier. This DLL is loaded dynamically through COM
        // or GetProcAddress; its generated import library is never consumed.
        // LNK4104 warns only about that import library, not the PE export ABI.
        // Suppress this one documented MSVC diagnostic for this cdylib only;
        // all other linker warnings (and every Rust warning) remain enabled.
        // https://learn.microsoft.com/cpp/error-messages/tool-errors/linker-tools-warning-lnk4104
        println!("cargo:rustc-cdylib-link-arg=/IGNORE:4104");
        // Produce deterministic PE outputs (fixed TimeDateStamp / reproducible
        // linker metadata) so routine host updates with no TIP source changes
        // produce byte-identical binaries and skip TIP redeployment.
        println!("cargo:rustc-cdylib-link-arg=/Brepro");
        println!("cargo:rustc-link-arg-bins=/Brepro");
    }
}
