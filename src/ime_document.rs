//! Synchronous IMM queries consume only a validated local document snapshot.
use anyremote_ime_bridge::model::Surrounding;
use std::mem::size_of;
use windows::Win32::UI::Input::Ime::RECONVERTSTRING;

pub fn document_feed(text: &Surrounding) -> Option<Vec<u8>> {
    text.validate().ok()?;
    let [start, length] = text.composition.unwrap_or(text.selection);
    let total = size_of::<RECONVERTSTRING>() + text.text.len() * 2;
    let fields = [
        total as u32,
        0,
        text.text.len() as u32,
        size_of::<RECONVERTSTRING>() as u32,
        length,
        start * 2,
        length,
        start * 2,
    ];
    let mut bytes = Vec::with_capacity(total);
    for value in fields {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    for value in &text.text {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    Some(bytes)
}
/// # Safety
/// `buffer` is the writable buffer supplied by Windows for WM_IME_REQUEST.
pub unsafe fn write_feed(text: &Surrounding, buffer: isize) -> isize {
    let Some(bytes) = document_feed(text) else {
        return 0;
    };
    if buffer == 0 {
        return bytes.len() as isize;
    }
    unsafe {
        let capacity = (buffer as *const u32).read_unaligned() as usize;
        if capacity < bytes.len() {
            return 0;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer as *mut u8, bytes.len());
    }
    buffer
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn document_feed_offsets_are_utf16_bytes_and_lengths_are_units() {
        let value = Surrounding {
            text: "前😀正在后".encode_utf16().collect(),
            selection: [4, 0],
            composition: Some([3, 2]),
        };
        let bytes = document_feed(&value).unwrap();
        let fields = bytes[..32]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|s| u32::from_le_bytes(*s))
            .collect::<Vec<_>>();
        assert_eq!(fields, vec![44, 0, 6, 32, 2, 6, 2, 6]);
        assert_eq!(
            &bytes[32..],
            &value
                .text
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>()
        );
        let mut buffer = vec![0xabu8; bytes.len() + 8];
        buffer[..4].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            unsafe { write_feed(&value, buffer.as_mut_ptr() as isize) },
            0
        );
        assert!(buffer[4..].iter().all(|v| *v == 0xab));
        buffer[..4].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        assert_ne!(
            unsafe { write_feed(&value, buffer.as_mut_ptr() as isize) },
            0
        );
        assert_eq!(&buffer[..bytes.len()], &bytes);
        assert!(buffer[bytes.len()..].iter().all(|v| *v == 0xab));
    }
}
