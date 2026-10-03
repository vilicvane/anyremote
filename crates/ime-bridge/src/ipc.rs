//! One bounded asynchronous request. Text and interface pointers never share a buffer.
use crate::model::{Operation, Reply};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    mem::size_of,
    sync::atomic::{AtomicU32, Ordering},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{Memory::*, Threading::*},
    },
    core::PCWSTR,
};
const BYTES: usize = 131072;
const HALF: usize = 65536;
const MAGIC: u32 = 0x494d4501;
#[derive(Serialize, Deserialize)]
pub enum Command {
    Attach { notice: String },
    Invoke(Operation),
    Detach,
}
#[repr(C)]
struct Header {
    magic: u32,
    pid: u32,
    tid: u32,
    owner: u32,
    request: u32,
    response: AtomicU32,
    cancelled: AtomicU32,
}
pub struct Mapping {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    event: HANDLE,
}
impl Mapping {
    pub fn name(owner: u32, nonce: u64) -> String {
        format!("Local\\AnyRemote.Ime.{owner}.{nonce:016x}")
    }
    fn map(handle: HANDLE, event: HANDLE) -> Result<Self> {
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, BYTES) };
        if view.Value.is_null() {
            unsafe {
                let _ = CloseHandle(handle);
                let _ = CloseHandle(event);
            }
            anyhow::bail!("map IME request");
        }
        Ok(Self {
            handle,
            view,
            event,
        })
    }
    pub fn create(name: &str, pid: u32, tid: u32, command: &Command) -> Result<Self> {
        let bytes = serde_json::to_vec(command)?;
        ensure!(
            bytes.len() <= HALF - size_of::<Header>(),
            "IME request too large"
        );
        let n = wide(name);
        let e = wide(&format!("{name}.done"));
        unsafe {
            let event = CreateEventW(None, true, false, PCWSTR(e.as_ptr()))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(event);
                anyhow::bail!("IME event collision");
            }
            let handle = match CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                BYTES as u32,
                PCWSTR(n.as_ptr()),
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = CloseHandle(event);
                    return Err(e.into());
                }
            };
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(event);
                let _ = CloseHandle(handle);
                anyhow::bail!("IME mapping collision");
            }
            let this = Self::map(handle, event)?;
            this.view.Value.cast::<Header>().write(Header {
                magic: MAGIC,
                pid,
                tid,
                owner: GetCurrentProcessId(),
                request: bytes.len() as u32,
                response: AtomicU32::new(0),
                cancelled: AtomicU32::new(0),
            });
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                this.view.Value.cast::<u8>().add(size_of::<Header>()),
                bytes.len(),
            );
            Ok(this)
        }
    }
    pub fn open(name: &str) -> Result<Self> {
        let n = wide(name);
        let e = wide(&format!("{name}.done"));
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(n.as_ptr()))?;
            let event = match OpenEventW(
                EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
                false,
                PCWSTR(e.as_ptr()),
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = CloseHandle(handle);
                    return Err(e.into());
                }
            };
            Self::map(handle, event)
        }
    }
    fn header(&self) -> &Header {
        unsafe { &*self.view.Value.cast::<Header>() }
    }
    pub fn command(&self, owner: u32) -> Result<Command> {
        let h = self.header();
        ensure!(
            h.magic == MAGIC
                && h.pid == std::process::id()
                && h.tid == unsafe { GetCurrentThreadId() }
                && h.owner == owner,
            "IME request identity mismatch"
        );
        let len = h.request as usize;
        ensure!(
            len > 0 && len <= HALF - size_of::<Header>(),
            "invalid IME request length"
        );
        Ok(serde_json::from_slice(unsafe {
            std::slice::from_raw_parts(self.view.Value.cast::<u8>().add(size_of::<Header>()), len)
        })?)
    }
    pub fn cancelled(&self) -> bool {
        self.header().cancelled.load(Ordering::Acquire) != 0
    }
    pub fn cancel(&self) {
        self.header().cancelled.store(1, Ordering::Release);
    }
    pub fn write(&self, reply: &Reply) -> Result<()> {
        let data = serde_json::to_vec(reply)?;
        ensure!(data.len() <= HALF, "IME response too large");
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.view.Value.cast::<u8>().add(HALF),
                data.len(),
            );
        }
        self.header()
            .response
            .store(data.len() as u32, Ordering::Release);
        unsafe {
            SetEvent(self.event)?;
        }
        Ok(())
    }
    pub fn wait(&self) -> Result<Reply> {
        self.wait_or_stop(None)
    }
    pub fn wait_or_stop(&self, stop: Option<HANDLE>) -> Result<Reply> {
        let result = unsafe {
            if let Some(stop) = stop {
                WaitForMultipleObjects(&[stop, self.event], false, 3000)
            } else {
                WaitForSingleObject(self.event, 3000)
            }
        };
        let completed = if stop.is_some() {
            WAIT_EVENT(WAIT_OBJECT_0.0 + 1)
        } else {
            WAIT_OBJECT_0
        };
        if result != completed {
            self.cancel();
            anyhow::bail!("IME edit deadline elapsed; result is unknown, do not retry text");
        }
        let len = self.header().response.load(Ordering::Acquire) as usize;
        ensure!(len > 0 && len <= HALF, "invalid IME response length");
        let reply: Reply = serde_json::from_slice(unsafe {
            std::slice::from_raw_parts(self.view.Value.cast::<u8>().add(HALF), len)
        })?;
        reply.context.validate()?;
        Ok(reply)
    }
}
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Context;
    fn request() -> (String, Mapping) {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let name = Mapping::name(
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed) as u64,
        );
        let map = Mapping::create(
            &name,
            std::process::id(),
            unsafe { GetCurrentThreadId() },
            &Command::Invoke(Operation::Snapshot),
        )
        .unwrap();
        (name, map)
    }
    #[test]
    fn snapshot_shutdown_cancels_pending_and_completed_reads() {
        let (_name, pending) = request();
        let stop = unsafe { CreateEventW(None, true, true, None).unwrap() };
        assert!(pending.wait_or_stop(Some(stop)).is_err());
        assert!(pending.cancelled());
        let (_name, completed) = request();
        completed
            .write(&Reply {
                accepted: true,
                detail: "snapshot".into(),
                context: Context::default(),
            })
            .unwrap();
        // Shutdown wins even when completion is already signaled, so a disposed
        // connection cannot publish late context or wait for another edit grant.
        assert!(completed.wait_or_stop(Some(stop)).is_err());
        assert!(completed.cancelled());
        unsafe {
            CloseHandle(stop).unwrap();
        }
    }
    #[test]
    fn mappings_validate_identity_collision_and_completion() {
        let (name, controller) = request();
        assert!(Mapping::create(&name, 0, 0, &Command::Detach).is_err());
        let target = Mapping::open(&name).unwrap();
        assert!(target.command(std::process::id() + 1).is_err());
        assert!(matches!(
            target.command(std::process::id()).unwrap(),
            Command::Invoke(Operation::Snapshot)
        ));
        assert!(!target.cancelled());
        controller.cancel();
        assert!(target.cancelled());
        let reply = Reply {
            accepted: false,
            detail: "cancelled".into(),
            context: Context::default(),
        };
        target.write(&reply).unwrap();
        assert_eq!(controller.wait().unwrap(), reply);
    }
    #[test]
    fn mapping_rejects_truncated_oversized_and_wrong_target_requests() {
        let (name, map) = request();
        let target = Mapping::open(&name).unwrap();
        unsafe {
            let h = map.view.Value.cast::<Header>();
            (*h).request = u32::MAX;
            assert!(target.command(std::process::id()).is_err());
            (*h).request = 1;
            assert!(target.command(std::process::id()).is_err());
            (*h).tid = 0;
            assert!(target.command(std::process::id()).is_err());
        }
        assert!(
            Mapping::create(
                &(name + ".oversize"),
                0,
                0,
                &Command::Attach {
                    notice: "x".repeat(HALF)
                }
            )
            .is_err()
        );
    }
}
