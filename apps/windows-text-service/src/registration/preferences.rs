//! Read-only recognition of Windows' retained disabled profile preferences.
//!
//! This is deliberately narrower than arbitrary HKCU TIP data. Machine
//! registration and user COM overrides are rejected separately by the caller.

use super::{Key, MAX_LANGUAGES, PROFILE, open};
use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::ERROR_NO_MORE_ITEMS,
        System::Registry::{REG_DWORD, RegEnumKeyExW, RegEnumValueW},
    },
    core::PWSTR,
};

#[derive(Default)]
struct Node {
    values: Vec<Value>,
    children: Vec<(String, Node)>,
}

struct Value {
    name: String,
    kind: u32,
    data: Vec<u8>,
}

pub(super) fn check_disabled(key: &Key) -> Result<()> {
    // Root, LanguageProfile, and at most one profile per language. Reads have
    // fixed name/data buffers and a total-node/depth bound, including mutations
    // by another process during enumeration. Every opened key is read-only.
    let mut remaining = 2 + 2 * MAX_LANGUAGES;
    let tree = read(key, 0, &mut remaining)?;
    validate(&tree, 0)
}

fn read(key: &Key, depth: usize, remaining: &mut usize) -> Result<Node> {
    ensure!(
        depth <= 3 && *remaining > 0,
        "TIP preference tree exceeds limits"
    );
    *remaining -= 1;
    let mut node = Node::default();
    for index in 0..=1 {
        let (mut name, mut data) = ([0u16; 64], [0u8; 4]);
        let (mut name_len, mut data_len, mut kind) = (name.len() as u32, data.len() as u32, 0);
        // SAFETY: both output buffers and their capacities are valid for the call.
        let status = unsafe {
            RegEnumValueW(
                key.0,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        status.ok()?;
        ensure!(index == 0, "TIP preference has extra values");
        ensure!(
            name_len < name.len() as u32 && data_len <= data.len() as u32,
            "invalid TIP preference value length"
        );
        node.values.push(Value {
            name: String::from_utf16(&name[..name_len as usize])?,
            kind,
            data: data[..data_len as usize].to_vec(),
        });
    }
    for index in 0..=MAX_LANGUAGES as u32 {
        let mut name = [0u16; 64];
        let mut name_len = name.len() as u32;
        // SAFETY: the name buffer and output length are live and capacity is exact.
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            return Ok(node);
        }
        status.ok()?;
        ensure!(
            index < MAX_LANGUAGES as u32 && name_len < name.len() as u32,
            "TIP preference children exceed limits"
        );
        let name = String::from_utf16(&name[..name_len as usize])?;
        let child = open(key.0, &name)?.context("TIP preferences changed during inspection")?;
        node.children
            .push((name, read(&child, depth + 1, remaining)?));
    }
    unreachable!("bounded enumeration returns or rejects the last entry")
}

fn validate(node: &Node, depth: usize) -> Result<()> {
    if depth == 3 {
        ensure!(
            node.children.is_empty(),
            "profile preference has nested keys"
        );
        ensure!(
            node.values.len() == 1,
            "profile preference is not explicitly disabled"
        );
        let value = &node.values[0];
        ensure!(
            value.name.eq_ignore_ascii_case("Enable")
                && value.kind == REG_DWORD.0
                && value.data == [0, 0, 0, 0],
            "profile preference is enabled or contains unknown data"
        );
        return Ok(());
    }
    ensure!(
        node.values.is_empty(),
        "TIP container has registration values"
    );
    ensure!(
        node.children.len() <= if depth == 1 { MAX_LANGUAGES } else { 1 },
        "TIP container has unrelated children"
    );
    for (name, child) in &node.children {
        let known = match depth {
            0 => name.eq_ignore_ascii_case("LanguageProfile"),
            1 => {
                name.len() == 10
                    && name.is_ascii()
                    && name[..2].eq_ignore_ascii_case("0x")
                    && name[2..].bytes().all(|c| c.is_ascii_hexdigit())
                    && u16::from_str_radix(&name[2..], 16).is_ok_and(|id| id != 0)
            }
            2 => name.eq_ignore_ascii_case(&format!("{{{PROFILE:?}}}")),
            _ => false,
        };
        ensure!(known, "TIP preference contains unknown key {name:?}");
        validate(child, depth + 1)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
