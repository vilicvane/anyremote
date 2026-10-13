fn main() {
    #[cfg(windows)]
    if let Err(error) = anyremote_debug_client::run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
    #[cfg(not(windows))]
    {
        eprintln!("anyremote-debug-client requires Windows");
        std::process::exit(1);
    }
}
