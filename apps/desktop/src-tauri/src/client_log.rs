use std::{
    backtrace::Backtrace,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct Sink {
    path: PathBuf,
    file: File,
    bytes: u64,
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

pub(crate) fn log_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_STATE_HOME")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    Some(base.join("AnyRemote").join("logs").join("client.log"))
}

fn rotate_if_large(path: &Path) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() < MAX_LOG_BYTES {
        return;
    }
    let prev = path.with_file_name("client.prev.log");
    let _ = fs::remove_file(&prev);
    let _ = fs::rename(path, &prev);
}

fn open_sink(path: PathBuf) -> Option<Sink> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).ok()?;
    }
    rotate_if_large(&path);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some(Sink { path, file, bytes })
}

fn timestamp_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub(crate) fn init() {
    if let Some(path) = log_path()
        && let Some(sink) = open_sink(path)
    {
        *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    write_line(&format!(
        "=== AnyRemote desktop started pid={} build={} ===",
        std::process::id(),
        env!("ANYREMOTE_BUILD_ID")
    ));

    #[cfg(windows)]
    anyremote_debug_client::set_diagnostic_sink(std::sync::Arc::new(write_line));

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_owned()
        };
        let bt = Backtrace::force_capture();
        write_line(&format!(
            "PANIC on thread '{thread_name}' at {location}: {payload}\n{bt}"
        ));
        previous(info);
    }));
}

pub(crate) fn write_line(message: &str) {
    let mut guard = SINK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sink) = guard.as_mut() else {
        return;
    };

    if sink.bytes >= MAX_LOG_BYTES {
        let path = sink.path.clone();
        *guard = None;
        if let Some(rotated) = open_sink(path) {
            *guard = Some(rotated);
        } else {
            return;
        }
    }

    let Some(sink) = guard.as_mut() else {
        return;
    };
    let line = format!(
        "[{} pid={}] {}\n",
        timestamp_ms(),
        std::process::id(),
        message
    );
    if sink.file.write_all(line.as_bytes()).is_ok() {
        let _ = sink.file.flush();
        sink.bytes = sink.bytes.saturating_add(line.len() as u64);
    }
}
