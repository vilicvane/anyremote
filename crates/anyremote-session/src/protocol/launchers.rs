use anyhow::{Result, ensure};

/// Validate application search text without changing what the peer submitted.
/// The complete UTF-8 string is bounded; whitespace-only and NUL are rejected.
pub fn validate_application_query(query: &str) -> Result<()> {
    ensure!(
        !query.trim().is_empty() && query.len() <= 128 && !query.contains('\0'),
        "application query must be nonempty and at most 128 UTF-8 bytes"
    );
    Ok(())
}

/// Validate one unquoted absolute Windows drive path to an executable.
///
/// This is platform-independent syntax validation, not command-line parsing or
/// a filesystem/authority check. The Host must independently reject nonlocal
/// drives and verify the exact admitted file before launch. No environment
/// expansion, separator normalization, or path-component resolution occurs.
pub fn validate_executable_path(path: &str) -> Result<()> {
    let bytes = path.as_bytes();
    ensure!(
        bytes.len() >= 7
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
            && path.encode_utf16().count() < 32767,
        "executable path must be an absolute drive path within the UTF-16 limit"
    );
    let relative = &path[3..];
    ensure!(
        !relative
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '|' | '?' | '*')),
        "executable path contains forbidden characters"
    );
    for component in relative.split('\\') {
        ensure!(
            !component.is_empty() && !component.ends_with(['.', ' ']) && !reserved_name(component),
            "executable path contains an invalid component"
        );
    }
    ensure!(
        relative
            .rsplit('.')
            .next()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")),
        "executable path must name an .exe file"
    );
    Ok(())
}

fn reserved_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    if ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if let Some(prefix) = stem.get(..3)
        && (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
    {
        return matches!(
            &stem[3..],
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        );
    }
    false
}
