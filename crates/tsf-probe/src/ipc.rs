//! One synchronous lab request. No pointers cross the process boundary.
use anyhow::{Result, ensure};
use std::{
    mem::size_of,
    sync::atomic::{AtomicU32, Ordering},
};
use windows::{
    Win32::{Foundation::*, System::Memory::*},
    core::PCWSTR,
};

const BYTES: usize = 32768;
const MAGIC: u32 = 0x54534631;
#[repr(C)]
struct Header {
    magic: u32,
    pid: u32,
    tid: u32,
    text: u32,
    length: AtomicU32,
}
pub struct Mapping {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}
impl Mapping {
    pub fn name(owner: u32, nonce: u64) -> Vec<u16> {
        format!("Local\\AnyRemote.TsfProbe.{owner}.{nonce:016x}")
            .encode_utf16()
            .chain(Some(0))
            .collect()
    }
    fn map(handle: HANDLE) -> Result<Self> {
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, BYTES) };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(handle);
            }
            anyhow::bail!(
                "map bounded TSF response: {}",
                windows::core::Error::from_thread()
            );
        }
        Ok(Self { handle, view })
    }
    pub fn create(name: &[u16], pid: u32, tid: u32, text: bool) -> Result<Self> {
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                BYTES as u32,
                PCWSTR(name.as_ptr()),
            )?
        };
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            anyhow::bail!("TSF response mapping name already exists");
        }
        let this = Self::map(handle)?;
        unsafe {
            this.view.Value.cast::<Header>().write(Header {
                magic: MAGIC,
                pid,
                tid,
                text: u32::from(text),
                length: AtomicU32::new(0),
            });
        }
        Ok(this)
    }
    pub fn open(name: &[u16]) -> Result<Self> {
        Self::map(unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(name.as_ptr()))? })
    }
    fn header(&self) -> &Header {
        unsafe { &*self.view.Value.cast::<Header>() }
    }
    pub fn validate(&self, pid: u32, tid: u32) -> Result<bool> {
        let h = self.header();
        ensure!(
            h.magic == MAGIC && h.pid == pid && h.tid == tid && h.text <= 1,
            "TSF request identity mismatch"
        );
        Ok(h.text != 0)
    }
    pub fn write(&self, value: &serde_json::Value) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        ensure!(
            bytes.len() <= BYTES - size_of::<Header>(),
            "TSF response too large"
        );
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.view.Value.cast::<u8>().add(size_of::<Header>()),
                bytes.len(),
            );
        }
        self.header()
            .length
            .store(bytes.len() as u32, Ordering::Release);
        Ok(())
    }
    pub fn read(&self) -> Result<serde_json::Value> {
        let len = self.header().length.load(Ordering::Acquire) as usize;
        ensure!(
            len > 0 && len <= BYTES - size_of::<Header>(),
            "TSF hook has not published a bounded response"
        );
        let bytes = unsafe {
            std::slice::from_raw_parts(self.view.Value.cast::<u8>().add(size_of::<Header>()), len)
        };
        Ok(serde_json::from_slice(bytes)?)
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bounded_response_preserves_identity_and_rejects_malformed_length() {
        let name = Mapping::name(std::process::id(), 0x746573742d747366);
        let owner = Mapping::create(&name, 123, 456, false).unwrap();
        assert!(Mapping::create(&name, 123, 456, false).is_err());
        let worker = Mapping::open(&name).unwrap();
        assert!(!worker.validate(123, 456).unwrap());
        assert!(worker.validate(124, 456).is_err());
        assert!(worker.validate(123, 457).is_err());
        assert!(owner.read().is_err());
        let value = json!({"selection":[4,10],"text":"输入"});
        worker.write(&value).unwrap();
        assert_eq!(owner.read().unwrap(), value);
        assert!(worker.write(&json!("x".repeat(BYTES))).is_err());
        assert_eq!(owner.read().unwrap(), value);
        worker.header().length.store(u32::MAX, Ordering::Release);
        assert!(owner.read().is_err());
    }
}
