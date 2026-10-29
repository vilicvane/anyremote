//! Restrict static helper imports before Rust startup can run.
fn main() {
    if std::env::var("TARGET").is_ok_and(|target| target.ends_with("windows-msvc")) {
        println!(
            "cargo:rustc-link-arg-bin=anyremote-windows-input-broker=/DEPENDENTLOADFLAG:0x800"
        );
    }
}
