//! COM `IDataObject` + on-demand streaming `IStream` for lazy virtual file
//! references on the Windows clipboard (`CFSTR_FILEDESCRIPTORW` +
//! `CFSTR_FILECONTENTS` + `CFSTR_PREFERREDDROPEFFECT`).
//!
//! No file contents are read or transferred when files are copied; bytes are
//! streamed chunk-by-chunk over QUIC only when Windows Explorer (or another
//! OLE consumer) pastes and reads each entry's `IStream`.

use anyhow::{Context, Result, ensure};
use anyremote_session::clipboard_sync::{ClipboardFormat, VirtualFileEntry};
use std::{
    mem::{ManuallyDrop, size_of},
    sync::{Arc, Mutex},
};
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY,
        System::{
            Com::{
                CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject,
                IDataObject_Impl, IEnumFORMATETC, IEnumFORMATETC_Impl, IEnumSTATDATA,
                ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATFLAG_NONAME,
                STATSTG, STGC, STGM_READ, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK,
                STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
            },
            DataExchange::RegisterClipboardFormatW,
            Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::DROPEFFECT_COPY,
        },
        UI::Shell::{
            CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT, FD_ATTRIBUTES,
            FD_FILESIZE, FD_PROGRESSUI, FD_WRITESTIME, FILEDESCRIPTORW,
        },
    },
    core::{BOOL, HRESULT, PWSTR, Ref, implement},
};

/// Chunked pull stream backed by a disposable QUIC `FetchFile` stream.
pub trait RemoteByteStream: Send {
    /// Returns `Ok(Some(chunk))` with non-empty bytes, `Ok(None)` at clean EOF,
    /// or `Err` on transport failure / cancellation / peer refusal.
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>>;
}

/// On-demand network fetcher shared by delayed-rendering formats and virtual
/// file `IStream` instances.
pub trait RemoteFetcher: Send + Sync + 'static {
    fn fetch_format(&self, generation: u64, format: ClipboardFormat) -> Result<Vec<u8>>;
    fn open_file_stream(
        &self,
        generation: u64,
        index: u32,
        offset: u64,
    ) -> Result<Box<dyn RemoteByteStream>>;
}

#[derive(Clone, Copy)]
pub(crate) struct VirtualFileFormats {
    pub(crate) file_descriptor_w: u16,
    pub(crate) file_contents: u16,
    pub(crate) preferred_drop_effect: u16,
    pub(crate) sync_marker: u16,
}

impl VirtualFileFormats {
    pub(crate) fn register() -> Result<Self> {
        // SAFETY: static Windows clipboard format names return session-stable atoms.
        unsafe {
            let file_descriptor_w = RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW);
            let file_contents = RegisterClipboardFormatW(CFSTR_FILECONTENTS);
            let preferred_drop_effect = RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT);
            let sync_marker =
                RegisterClipboardFormatW(windows::core::w!("AnyRemoteClipboardSyncMarker"));
            ensure!(
                file_descriptor_w != 0
                    && file_contents != 0
                    && preferred_drop_effect != 0
                    && sync_marker != 0,
                "cannot register OLE virtual file clipboard formats"
            );
            Ok(Self {
                file_descriptor_w: file_descriptor_w as u16,
                file_contents: file_contents as u16,
                preferred_drop_effect: preferred_drop_effect as u16,
                sync_marker: sync_marker as u16,
            })
        }
    }
}

fn alloc_hglobal(bytes: &[u8]) -> windows::core::Result<HGLOBAL> {
    // SAFETY: allocates movable zero-initialized global memory and copies `bytes`.
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1))?;
        let ptr = GlobalLock(mem).cast::<u8>();
        if ptr.is_null() {
            let _ = GlobalFree(Some(mem));
            return Err(E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        let _ = GlobalUnlock(mem);
        Ok(mem)
    }
}

fn filetime_from_u64(raw: u64) -> FILETIME {
    FILETIME {
        dwLowDateTime: raw as u32,
        dwHighDateTime: (raw >> 32) as u32,
    }
}

/// Builds raw `FILEGROUPDESCRIPTORW` bytes matching Win32 ABI (`cItems` + packed
/// `FILEDESCRIPTORW` array).
pub(crate) fn build_file_group_descriptor_bytes(entries: &[VirtualFileEntry]) -> Result<Vec<u8>> {
    ensure!(!entries.is_empty(), "empty virtual file list");
    let count = u32::try_from(entries.len()).context("virtual file count overflow")?;
    let total = size_of::<u32>()
        .checked_add(entries.len().saturating_mul(size_of::<FILEDESCRIPTORW>()))
        .context("FILEGROUPDESCRIPTORW size overflow")?;
    let mut bytes = vec![0u8; total];
    bytes[..4].copy_from_slice(&count.to_le_bytes());

    for (index, entry) in entries.iter().enumerate() {
        let mut desc = FILEDESCRIPTORW::default();
        let mut flags = (FD_ATTRIBUTES.0 | FD_PROGRESSUI.0) as u32;
        if entry.is_dir {
            desc.dwFileAttributes = entry.attributes | FILE_ATTRIBUTE_DIRECTORY.0;
        } else {
            flags |= FD_FILESIZE.0 as u32;
            desc.dwFileAttributes = entry.attributes & !FILE_ATTRIBUTE_DIRECTORY.0;
            desc.nFileSizeLow = entry.size as u32;
            desc.nFileSizeHigh = (entry.size >> 32) as u32;
        }
        if entry.modified_filetime != 0 {
            flags |= FD_WRITESTIME.0 as u32;
            desc.ftLastWriteTime = filetime_from_u64(entry.modified_filetime);
        }
        desc.dwFlags = flags;

        let win_rel = entry.rel_path.replace('/', "\\");
        let units: Vec<u16> = win_rel.encode_utf16().collect();
        let mut file_name = [0u16; 260];
        ensure!(
            !units.is_empty() && units.len() < file_name.len(),
            "virtual file relative path exceeds FILEDESCRIPTORW.cFileName"
        );
        file_name[..units.len()].copy_from_slice(&units);
        desc.cFileName = file_name;

        let offset = size_of::<u32>() + index * size_of::<FILEDESCRIPTORW>();
        // SAFETY: `offset + size_of::<FILEDESCRIPTORW>() <= bytes.len()`.
        unsafe {
            std::ptr::write_unaligned(
                bytes.as_mut_ptr().add(offset).cast::<FILEDESCRIPTORW>(),
                desc,
            );
        }
    }
    Ok(bytes)
}

pub(crate) fn create_virtual_files_data_object(
    generation: u64,
    entries: Vec<VirtualFileEntry>,
    fetcher: Arc<dyn RemoteFetcher>,
) -> Result<IDataObject> {
    ensure!(!entries.is_empty(), "empty virtual files offer");
    let formats = VirtualFileFormats::register()?;
    let object: IDataObject = VirtualFilesDataObject {
        generation,
        entries: Arc::new(entries),
        fetcher,
        formats,
    }
    .into();
    Ok(object)
}

#[implement(IDataObject)]
struct VirtualFilesDataObject {
    generation: u64,
    entries: Arc<Vec<VirtualFileEntry>>,
    fetcher: Arc<dyn RemoteFetcher>,
    formats: VirtualFileFormats,
}

impl VirtualFilesDataObject {
    fn match_format(&self, fmt: &FORMATETC) -> Option<MatchedFormat> {
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return None;
        }
        if fmt.cfFormat == self.formats.file_descriptor_w {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) != 0 && (fmt.lindex == -1 || fmt.lindex == 0) {
                return Some(MatchedFormat::FileDescriptor);
            }
            return None;
        }
        if fmt.cfFormat == self.formats.preferred_drop_effect {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) != 0 && (fmt.lindex == -1 || fmt.lindex == 0) {
                return Some(MatchedFormat::PreferredDropEffect);
            }
            return None;
        }
        if fmt.cfFormat == self.formats.sync_marker {
            if (fmt.tymed & TYMED_HGLOBAL.0 as u32) != 0 && (fmt.lindex == -1 || fmt.lindex == 0) {
                return Some(MatchedFormat::SyncMarker);
            }
            return None;
        }
        if fmt.cfFormat == self.formats.file_contents {
            if (fmt.tymed & TYMED_ISTREAM.0 as u32) != 0
                && fmt.lindex >= 0
                && let Some(entry) = self.entries.get(fmt.lindex as usize)
                && !entry.is_dir
            {
                return Some(MatchedFormat::FileContents(fmt.lindex as usize));
            }
            return None;
        }
        None
    }
}

enum MatchedFormat {
    FileDescriptor,
    PreferredDropEffect,
    SyncMarker,
    FileContents(usize),
}

/// Guards COM vtable methods returning `HRESULT` so an unexpected Rust panic
/// can never unwind across an `extern "system"` boundary and abort the process.
fn catch_com_hresult<F: FnOnce() -> HRESULT>(f: F) -> HRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(E_UNEXPECTED)
}

/// Guards COM vtable methods returning `windows::core::Result<T>` against
/// unwinding across an `extern "system"` boundary.
fn catch_com_result<T, F: FnOnce() -> windows::core::Result<T>>(f: F) -> windows::core::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(E_UNEXPECTED.into()))
}

impl IDataObject_Impl for VirtualFilesDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        catch_com_result(|| {
            if pformatetcin.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: COM supplies a readable `FORMATETC` pointer (non-null checked above).
            let fmt = unsafe { &*pformatetcin };
            match self.match_format(fmt) {
                Some(MatchedFormat::FileDescriptor) => {
                    let bytes = build_file_group_descriptor_bytes(&self.entries)
                        .map_err(|_| windows::core::Error::from(E_FAIL))?;
                    let mem = alloc_hglobal(&bytes)?;
                    Ok(STGMEDIUM {
                        tymed: TYMED_HGLOBAL.0 as u32,
                        u: STGMEDIUM_0 { hGlobal: mem },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                }
                Some(MatchedFormat::PreferredDropEffect) => {
                    let effect = DROPEFFECT_COPY.0.to_le_bytes();
                    let mem = alloc_hglobal(&effect)?;
                    Ok(STGMEDIUM {
                        tymed: TYMED_HGLOBAL.0 as u32,
                        u: STGMEDIUM_0 { hGlobal: mem },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                }
                Some(MatchedFormat::SyncMarker) => {
                    let mem = alloc_hglobal(&[1u8])?;
                    Ok(STGMEDIUM {
                        tymed: TYMED_HGLOBAL.0 as u32,
                        u: STGMEDIUM_0 { hGlobal: mem },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                }
                Some(MatchedFormat::FileContents(index)) => {
                    let entry = &self.entries[index];
                    let stream: IStream = RemoteFileStream::new(
                        self.generation,
                        index as u32,
                        entry.size,
                        entry.modified_filetime,
                        entry.rel_path.clone(),
                        Arc::clone(&self.fetcher),
                    )
                    .into();
                    Ok(STGMEDIUM {
                        tymed: TYMED_ISTREAM.0 as u32,
                        u: STGMEDIUM_0 {
                            pstm: ManuallyDrop::new(Some(stream)),
                        },
                        pUnkForRelease: ManuallyDrop::new(None),
                    })
                }
                None => Err(DV_E_FORMATETC.into()),
            }
        })
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        catch_com_hresult(|| {
            if pformatetc.is_null() {
                return E_POINTER;
            }
            // SAFETY: COM supplies a readable `FORMATETC` pointer (non-null checked above).
            let fmt = unsafe { &*pformatetc };
            if self.match_format(fmt).is_some() {
                S_OK
            } else {
                DV_E_FORMATETC
            }
        })
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            // SAFETY: caller provides writable `FORMATETC` out pointer.
            unsafe {
                (*pformatetcout).ptd = std::ptr::null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        catch_com_result(|| {
            if dwdirection != DATADIR_GET.0 as u32 {
                return Err(E_NOTIMPL.into());
            }
            let formats = vec![
                FORMATETC {
                    cfFormat: self.formats.file_descriptor_w,
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                },
                FORMATETC {
                    cfFormat: self.formats.file_contents,
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_ISTREAM.0 as u32,
                },
                FORMATETC {
                    cfFormat: self.formats.preferred_drop_effect,
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                },
                FORMATETC {
                    cfFormat: self.formats.sync_marker,
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                },
            ];
            Ok(FormatEtcEnum {
                formats,
                cursor: Mutex::new(0),
            }
            .into())
        })
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IEnumFORMATETC)]
struct FormatEtcEnum {
    formats: Vec<FORMATETC>,
    // `#[implement]` exposes `IAgileObject`, so COM RPC worker threads may
    // invoke `IEnumFORMATETC` methods concurrently without STA serialization.
    cursor: Mutex<usize>,
}

impl IEnumFORMATETC_Impl for FormatEtcEnum_Impl {
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        catch_com_hresult(|| {
            if rgelt.is_null() || (pceltfetched.is_null() && celt != 1) {
                return E_POINTER;
            }
            let mut cursor = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
            let start = *cursor;
            let available = self.formats.len().saturating_sub(start);
            let count = available.min(celt as usize);
            // SAFETY: COM supplies `celt` writable `FORMATETC` slots and optional fetched count.
            unsafe {
                for i in 0..count {
                    rgelt.add(i).write(self.formats[start + i]);
                }
                if !pceltfetched.is_null() {
                    *pceltfetched = count as u32;
                }
            }
            *cursor = start + count;
            if count == celt as usize {
                S_OK
            } else {
                S_FALSE
            }
        })
    }

    fn Skip(&self, celt: u32) -> windows::core::Result<()> {
        catch_com_result(|| {
            let mut cursor = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
            let next = cursor.saturating_add(celt as usize);
            if next > self.formats.len() {
                *cursor = self.formats.len();
                Err(S_FALSE.into())
            } else {
                *cursor = next;
                Ok(())
            }
        })
    }

    fn Reset(&self) -> windows::core::Result<()> {
        catch_com_result(|| {
            *self.cursor.lock().unwrap_or_else(|e| e.into_inner()) = 0;
            Ok(())
        })
    }

    fn Clone(&self) -> windows::core::Result<IEnumFORMATETC> {
        catch_com_result(|| {
            let pos = *self.cursor.lock().unwrap_or_else(|e| e.into_inner());
            Ok(FormatEtcEnum {
                formats: self.formats.clone(),
                cursor: Mutex::new(pos),
            }
            .into())
        })
    }
}

struct StreamState {
    position: u64,
    active: Option<Box<dyn RemoteByteStream>>,
    buffer: Vec<u8>,
    buf_pos: usize,
}

#[implement(IStream)]
struct RemoteFileStream {
    generation: u64,
    index: u32,
    size: u64,
    modified_filetime: u64,
    name: String,
    fetcher: Arc<dyn RemoteFetcher>,
    state: Mutex<StreamState>,
}

impl RemoteFileStream {
    fn new(
        generation: u64,
        index: u32,
        size: u64,
        modified_filetime: u64,
        name: String,
        fetcher: Arc<dyn RemoteFetcher>,
    ) -> Self {
        Self {
            generation,
            index,
            size,
            modified_filetime,
            name,
            fetcher,
            state: Mutex::new(StreamState {
                position: 0,
                active: None,
                buffer: Vec::new(),
                buf_pos: 0,
            }),
        }
    }
}

impl ISequentialStream_Impl for RemoteFileStream_Impl {
    fn Read(&self, pv: *mut std::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        catch_com_hresult(|| {
            if cb > 0 && pv.is_null() {
                return E_POINTER;
            }
            if !pcbread.is_null() {
                // SAFETY: non-null caller out pointer for read byte count.
                unsafe {
                    *pcbread = 0;
                }
            }
            if cb == 0 {
                return S_OK;
            }

            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.position >= self.size {
                return S_FALSE;
            }

            let want = (cb as usize).min((self.size - state.position) as usize);
            let mut written = 0usize;

            while written < want {
                if state.buf_pos < state.buffer.len() {
                    let take = (state.buffer.len() - state.buf_pos).min(want - written);
                    // SAFETY: `pv` points to at least `cb >= want` writable bytes.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            state.buffer.as_ptr().add(state.buf_pos),
                            pv.cast::<u8>().add(written),
                            take,
                        );
                    }
                    state.buf_pos += take;
                    state.position += take as u64;
                    written += take;
                    if state.buf_pos >= state.buffer.len() {
                        state.buffer.clear();
                        state.buf_pos = 0;
                    }
                    continue;
                }

                if state.active.is_none() {
                    match self
                        .fetcher
                        .open_file_stream(self.generation, self.index, state.position)
                    {
                        Ok(stream) => state.active = Some(stream),
                        Err(_) => {
                            if !pcbread.is_null() {
                                // SAFETY: non-null caller out pointer.
                                unsafe {
                                    *pcbread = written as u32;
                                }
                            }
                            return E_FAIL;
                        }
                    }
                }

                let next = state
                    .active
                    .as_mut()
                    .expect("stream initialized")
                    .next_chunk();
                match next {
                    Ok(Some(chunk)) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        state.buffer = chunk;
                        state.buf_pos = 0;
                    }
                    Ok(None) => {
                        state.active = None;
                        if state.position < self.size {
                            if !pcbread.is_null() {
                                // SAFETY: non-null caller out pointer.
                                unsafe {
                                    *pcbread = written as u32;
                                }
                            }
                            return E_FAIL;
                        }
                        break;
                    }
                    Err(_) => {
                        state.active = None;
                        if !pcbread.is_null() {
                            // SAFETY: non-null caller out pointer.
                            unsafe {
                                *pcbread = written as u32;
                            }
                        }
                        return E_FAIL;
                    }
                }
            }

            if !pcbread.is_null() {
                // SAFETY: non-null caller out pointer.
                unsafe {
                    *pcbread = written as u32;
                }
            }
            if written == cb as usize {
                S_OK
            } else {
                S_FALSE
            }
        })
    }

    fn Write(&self, _pv: *const std::ffi::c_void, _cb: u32, _pcbwritten: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for RemoteFileStream_Impl {
    fn Seek(
        &self,
        dlibmove: i64,
        dworigin: STREAM_SEEK,
        plibnewposition: *mut u64,
    ) -> windows::core::Result<()> {
        catch_com_result(|| {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let base = match dworigin {
                STREAM_SEEK_SET => 0i128,
                STREAM_SEEK_CUR => i128::from(state.position),
                STREAM_SEEK_END => i128::from(self.size),
                _ => return Err(STG_E_INVALIDFUNCTION.into()),
            };
            let target = base + i128::from(dlibmove);
            if target < 0 || target > i128::from(self.size) {
                return Err(STG_E_INVALIDFUNCTION.into());
            }
            let target = target as u64;
            if target != state.position {
                state.position = target;
                state.active = None;
                state.buffer.clear();
                state.buf_pos = 0;
            }
            if !plibnewposition.is_null() {
                // SAFETY: non-null caller out pointer for new stream position.
                unsafe {
                    *plibnewposition = state.position;
                }
            }
            Ok(())
        })
    }

    fn SetSize(&self, _libnewsize: u64) -> windows::core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(
        &self,
        pstm: Ref<IStream>,
        cb: u64,
        pcbread: *mut u64,
        pcbwritten: *mut u64,
    ) -> windows::core::Result<()> {
        catch_com_result(|| {
            let dest = pstm.ok()?;
            let mut total_read = 0u64;
            let mut total_written = 0u64;
            let mut remaining = cb;
            let mut buf = vec![0u8; 64 * 1024];

            while remaining > 0 {
                let step = remaining.min(buf.len() as u64) as u32;
                let mut read = 0u32;
                let hr = self.Read(buf.as_mut_ptr().cast(), step, &mut read);
                if hr.is_err() {
                    return Err(hr.into());
                }
                if read == 0 {
                    break;
                }
                total_read += u64::from(read);
                let mut written = 0u32;
                // SAFETY: `dest` is a live caller-supplied COM `IStream` and `buf[..read]` is valid.
                let write_hr = unsafe { dest.Write(buf.as_ptr().cast(), read, Some(&mut written)) };
                if write_hr.is_err() {
                    return Err(write_hr.into());
                }
                total_written += u64::from(written);
                remaining -= u64::from(read);
                if read < step {
                    break;
                }
            }

            if !pcbread.is_null() {
                // SAFETY: non-null caller out pointer.
                unsafe {
                    *pcbread = total_read;
                }
            }
            if !pcbwritten.is_null() {
                // SAFETY: non-null caller out pointer.
                unsafe {
                    *pcbwritten = total_written;
                }
            }
            Ok(())
        })
    }

    fn Commit(&self, _grfcommitflags: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(
        &self,
        _liboffset: u64,
        _cb: u64,
        _dwlocktype: &LOCKTYPE,
    ) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(
        &self,
        _liboffset: u64,
        _cb: u64,
        _dwlocktype: u32,
    ) -> windows::core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, pstatstg: *mut STATSTG, grfstatflag: &STATFLAG) -> windows::core::Result<()> {
        catch_com_result(|| {
            if pstatstg.is_null() {
                return Err(E_POINTER.into());
            }
            let pwcs_name = if (grfstatflag.0 & STATFLAG_NONAME.0) == 0 {
                let leaf = self.name.rsplit('/').next().unwrap_or(self.name.as_str());
                let wide: Vec<u16> = leaf.encode_utf16().chain(Some(0)).collect();
                let byte_len = wide.len() * size_of::<u16>();
                // SAFETY: allocates COM task memory returned to caller via `STATSTG.pwcsName`.
                unsafe {
                    let raw = CoTaskMemAlloc(byte_len).cast::<u16>();
                    if raw.is_null() {
                        return Err(E_OUTOFMEMORY.into());
                    }
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len());
                    PWSTR(raw)
                }
            } else {
                PWSTR::null()
            };

            let stat = STATSTG {
                pwcsName: pwcs_name,
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.size,
                mtime: filetime_from_u64(self.modified_filetime),
                grfMode: STGM_READ,
                ..Default::default()
            };
            // SAFETY: `pstatstg` is a validated writable COM out pointer.
            unsafe {
                pstatstg.write(stat);
            }
            Ok(())
        })
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        catch_com_result(|| {
            let pos = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .position;
            let cloned = RemoteFileStream::new(
                self.generation,
                self.index,
                self.size,
                self.modified_filetime,
                self.name.clone(),
                Arc::clone(&self.fetcher),
            );
            cloned
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .position = pos;
            Ok(cloned.into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows::Win32::System::Ole::ReleaseStgMedium;

    struct SliceStream {
        data: Vec<u8>,
        offset: usize,
        chunk: usize,
    }

    impl RemoteByteStream for SliceStream {
        fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
            if self.offset >= self.data.len() {
                return Ok(None);
            }
            let end = (self.offset + self.chunk).min(self.data.len());
            let out = self.data[self.offset..end].to_vec();
            self.offset = end;
            Ok(Some(out))
        }
    }

    struct MockFetcher {
        files: Vec<Vec<u8>>,
        opens: AtomicUsize,
    }

    impl RemoteFetcher for MockFetcher {
        fn fetch_format(&self, _generation: u64, _format: ClipboardFormat) -> Result<Vec<u8>> {
            anyhow::bail!("unexpected format fetch")
        }

        fn open_file_stream(
            &self,
            _generation: u64,
            index: u32,
            offset: u64,
        ) -> Result<Box<dyn RemoteByteStream>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            let data = self
                .files
                .get(index as usize)
                .context("missing mock file")?;
            Ok(Box::new(SliceStream {
                data: data[offset as usize..].to_vec(),
                offset: 0,
                chunk: 7,
            }))
        }
    }

    #[test]
    fn virtual_files_data_object_streams_lazily_on_read_and_supports_seek() {
        let payload = b"AnyRemote lazy virtual file streaming payload 0123456789!".to_vec();
        let fetcher = Arc::new(MockFetcher {
            files: vec![Vec::new(), payload.clone()],
            opens: AtomicUsize::new(0),
        });
        let entries = vec![
            VirtualFileEntry {
                rel_path: "文件夹".into(),
                is_dir: true,
                size: 0,
                modified_filetime: 0,
                attributes: FILE_ATTRIBUTE_DIRECTORY.0,
            },
            VirtualFileEntry {
                rel_path: "文件夹/文档.bin".into(),
                is_dir: false,
                size: payload.len() as u64,
                modified_filetime: 133_500_000_000_000_000,
                attributes: 0x20,
            },
        ];

        let formats = VirtualFileFormats::register().unwrap();
        let obj = create_virtual_files_data_object(42, entries, fetcher.clone()).unwrap();

        // Describing metadata must trigger zero file stream opens.
        let desc_fmt = FORMATETC {
            cfFormat: formats.file_descriptor_w,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: local in-process COM object created above.
        unsafe {
            assert_eq!(obj.QueryGetData(&desc_fmt), S_OK);
            let mut med = obj.GetData(&desc_fmt).unwrap();
            assert_eq!(med.tymed, TYMED_HGLOBAL.0 as u32);
            let ptr = GlobalLock(med.u.hGlobal).cast::<u8>();
            let count = u32::from_le_bytes(std::slice::from_raw_parts(ptr, 4).try_into().unwrap());
            assert_eq!(count, 2);
            let second = std::ptr::read_unaligned(
                ptr.add(4 + size_of::<FILEDESCRIPTORW>())
                    .cast::<FILEDESCRIPTORW>(),
            );
            assert_eq!(second.nFileSizeLow as usize, payload.len());
            let file_name = second.cFileName;
            let end = file_name.iter().position(|c| *c == 0).unwrap();
            assert_eq!(
                String::from_utf16(&file_name[..end]).unwrap(),
                r"文件夹\文档.bin"
            );
            let _ = GlobalUnlock(med.u.hGlobal);
            ReleaseStgMedium(&mut med);
        }
        assert_eq!(fetcher.opens.load(Ordering::SeqCst), 0);

        // Requesting the IStream itself must still perform zero network opens!
        let content_fmt = FORMATETC {
            cfFormat: formats.file_contents,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: 1,
            tymed: TYMED_ISTREAM.0 as u32,
        };
        // SAFETY: local in-process COM object created above.
        unsafe {
            assert_eq!(obj.QueryGetData(&content_fmt), S_OK);
            let mut med = obj.GetData(&content_fmt).unwrap();
            let stream = (*med.u.pstm).clone().unwrap();
            assert_eq!(fetcher.opens.load(Ordering::SeqCst), 0);

            let mut stat = STATSTG::default();
            stream.Stat(&mut stat, STATFLAG_NONAME).unwrap();
            assert_eq!(stat.cbSize, payload.len() as u64);
            assert_eq!(fetcher.opens.load(Ordering::SeqCst), 0);

            let mut out = vec![0u8; payload.len()];
            let mut total = 0usize;
            while total < out.len() {
                let mut got = 0u32;
                let hr = stream.Read(
                    out.as_mut_ptr().add(total).cast(),
                    (out.len() - total) as u32,
                    Some(&mut got),
                );
                assert!(hr.is_ok());
                if got == 0 {
                    break;
                }
                total += got as usize;
            }
            assert_eq!(total, payload.len());
            assert_eq!(out, payload);
            assert_eq!(fetcher.opens.load(Ordering::SeqCst), 1);

            // Seeking back and reading a suffix reopens at the exact offset.
            let mut new_pos = 0u64;
            stream
                .Seek(10, STREAM_SEEK_SET, Some(&mut new_pos))
                .unwrap();
            assert_eq!(new_pos, 10);
            let mut tail = vec![0u8; 12];
            let mut got = 0u32;
            assert_eq!(
                stream.Read(tail.as_mut_ptr().cast(), 12, Some(&mut got)),
                S_OK
            );
            assert_eq!(got, 12);
            assert_eq!(&tail, &payload[10..22]);
            assert_eq!(fetcher.opens.load(Ordering::SeqCst), 2);

            ReleaseStgMedium(&mut med);
        }
    }

    #[test]
    fn com_stream_catches_fetcher_panics_and_rejects_premature_eof() {
        struct PanicFetcher;
        impl RemoteFetcher for PanicFetcher {
            fn fetch_format(&self, _g: u64, _f: ClipboardFormat) -> Result<Vec<u8>> {
                panic!("simulated format panic")
            }
            fn open_file_stream(
                &self,
                _g: u64,
                _i: u32,
                _o: u64,
            ) -> Result<Box<dyn RemoteByteStream>> {
                panic!("simulated open panic")
            }
        }

        let formats = VirtualFileFormats::register().unwrap();
        let entry = VirtualFileEntry {
            rel_path: "app.exe".into(),
            is_dir: false,
            size: 100,
            modified_filetime: 0,
            attributes: 0x20,
        };
        let content_fmt = FORMATETC {
            cfFormat: formats.file_contents,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: 0,
            tymed: TYMED_ISTREAM.0 as u32,
        };

        // Panicking fetcher must convert cleanly to `E_UNEXPECTED` without aborting.
        let panic_obj =
            create_virtual_files_data_object(1, vec![entry.clone()], Arc::new(PanicFetcher))
                .unwrap();
        // SAFETY: local in-process COM object created above.
        unsafe {
            let mut med = panic_obj.GetData(&content_fmt).unwrap();
            let stream = (*med.u.pstm).clone().unwrap();
            let mut buf = [0u8; 16];
            let mut got = 99u32;
            let hr = stream.Read(buf.as_mut_ptr().cast(), 16, Some(&mut got));
            assert_eq!(hr, E_UNEXPECTED);
            assert_eq!(got, 0);
            ReleaseStgMedium(&mut med);
        }

        // Underlying stream terminating before `entry.size` must fail with `E_FAIL`.
        let short_fetcher = Arc::new(MockFetcher {
            files: vec![vec![0x5Au8; 10]],
            opens: AtomicUsize::new(0),
        });
        let short_obj = create_virtual_files_data_object(2, vec![entry], short_fetcher).unwrap();
        // SAFETY: local in-process COM object created above.
        unsafe {
            let mut med = short_obj.GetData(&content_fmt).unwrap();
            let stream = (*med.u.pstm).clone().unwrap();
            let mut buf = [0u8; 32];
            let mut got = 0u32;
            let hr = stream.Read(buf.as_mut_ptr().cast(), 32, Some(&mut got));
            assert_eq!(hr, E_FAIL);
            assert_eq!(got, 10);
            ReleaseStgMedium(&mut med);
        }
    }
}
