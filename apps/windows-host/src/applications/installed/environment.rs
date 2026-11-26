//! Expand metadata against the current Host environment, without shell parsing.
use windows::{Win32::System::Environment::ExpandEnvironmentStringsW, core::PCWSTR};

pub(super) fn expand(text: &str) -> Option<String> {
    let mut input: Vec<_> = text.encode_utf16().collect();
    if input.len() >= 32767 || input.contains(&0) {
        return None;
    }
    input.push(0);
    let mut output = vec![0u16; 32768];
    // SAFETY: terminated checked input and fixed output. This only reads the
    // current process environment; it never executes or resolves a target.
    let count =
        unsafe { ExpandEnvironmentStringsW(PCWSTR(input.as_ptr()), Some(&mut output)) } as usize;
    if count == 0 || count > output.len() || output[count - 1] != 0 {
        return None;
    }
    let expanded = String::from_utf16(&output[..count - 1]).ok()?;
    // Windows leaves unknown variables unchanged. Such paths (and literal
    // percent metadata) are unsupported, rather than treated as a real target.
    (!expanded.contains('%')).then_some(expanded)
}
