pub(super) use crate::local_executable::{lexical, retain};
use std::path::{Path, PathBuf};

pub(super) fn canonical(path: &Path, directory: bool) -> Option<PathBuf> {
    if !directory && !path.extension()?.eq_ignore_ascii_case("exe") {
        return None;
    }
    let _pins = retain(path, directory, false)?;
    let resolved = std::fs::canonicalize(path).ok()?;
    let text = resolved.to_str()?.strip_prefix(r"\\?\")?;
    let normalized = PathBuf::from(text);
    lexical(&normalized).then_some(normalized)
}
