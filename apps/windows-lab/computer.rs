//! Gate for the private text deployment utility and native text oracle.
use anyhow::{Result, ensure};
use windows::{
    Win32::System::SystemInformation::{ComputerNamePhysicalNetBIOS, GetComputerNameExW},
    core::PWSTR,
};

pub(super) fn require_text_lab(extra_fixture_names: &[&str]) -> Result<()> {
    let mut name = [0u16; 256];
    let mut len = name.len() as u32;
    // SAFETY: the native API fills a bounded UTF-16 buffer on this machine.
    // A caller-supplied COMPUTERNAME environment variable cannot admit a machine.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalNetBIOS,
            Some(PWSTR(name.as_mut_ptr())),
            &mut len,
        )?;
    }
    let name = String::from_utf16(&name[..len as usize])?;
    ensure!(
        ["ANYREMOTE-LAB", "ANYREMOTE-A9457"]
            .iter()
            .chain(extra_fixture_names)
            .any(|lab| name.eq_ignore_ascii_case(lab)),
        "this tool requires a dedicated AnyRemote text lab VM"
    );
    Ok(())
}
