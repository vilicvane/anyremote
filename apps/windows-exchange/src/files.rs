use anyhow::{Context, Result, bail, ensure};
use anyremote_session::{
    clipboard_sync::{MAX_VIRTUAL_FILE_BYTES, MAX_VIRTUAL_FILES, VirtualFileEntry},
    exchange::{
        FileItem, MAX_BYTES, MAX_FILES, MAX_PATH_DEPTH, Manifest, valid_name, valid_relative_path,
    },
};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom},
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
};
use windows::{
    Win32::{
        Foundation::HANDLE,
        Globalization::{CSTR_EQUAL, CompareStringOrdinal},
        Storage::FileSystem::*,
    },
    core::PCWSTR,
};

pub(crate) struct SourceFile {
    pub item: FileItem,
    pub file: File,
}

pub(crate) struct SourceBatch {
    pub directories: Vec<String>,
    pub files: Vec<SourceFile>,
}

/// A clipboard recipient publishes the paths only after every item, digest
/// and stream FIN has been verified. Dropping an unpublished batch rolls back.
pub(crate) struct Staged {
    // Hold the directory itself without delete/write sharing while creating
    // the batch. It cannot be renamed or converted to a reparse point.
    _directory_handle: File,
    pub directory: tempfile::TempDir,
    pub paths: Vec<PathBuf>,
    top_seen: HashSet<String>,
}
impl Staged {
    pub fn new() -> Result<Self> {
        let root = std::env::temp_dir();
        checked_local_path(&root, false)?;
        let directory = tempfile::Builder::new()
            .prefix("AnyRemote-")
            .tempdir_in(root)?;
        let handle = open_ordinary_dir(directory.path(), false)?;
        Ok(Self {
            _directory_handle: handle,
            directory,
            paths: Vec::new(),
            top_seen: HashSet::new(),
        })
    }

    fn record_top_level(&mut self, rel_path: &str) {
        if let Some(top) = rel_path.split('/').next().filter(|s| !s.is_empty())
            && self.top_seen.insert(top.to_uppercase())
        {
            self.paths.push(self.directory.path().join(top));
        }
    }

    fn ensure_subdir(&self, rel_dir: &str) -> Result<PathBuf> {
        ensure!(
            valid_relative_path(rel_dir),
            "invalid clipboard directory path"
        );
        let mut current = self.directory.path().to_path_buf();
        for segment in rel_dir.split('/') {
            current.push(segment);
            if !current.exists() {
                fs::create_dir(&current)?;
            }
            let _dir_handle = open_ordinary_dir(&current, false)?;
        }
        Ok(current)
    }

    pub fn create_dir(&mut self, rel_dir: &str) -> Result<()> {
        self.ensure_subdir(rel_dir)?;
        self.record_top_level(rel_dir);
        Ok(())
    }

    pub fn create(&mut self, rel_file: &str) -> Result<File> {
        ensure!(valid_relative_path(rel_file), "invalid clipboard file name");
        let path = if let Some((parent_rel, leaf)) = rel_file.rsplit_once('/') {
            self.ensure_subdir(parent_rel)?.join(leaf)
        } else {
            self.directory.path().join(rel_file)
        };
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            // A cancelled Tokio write can still hold the handle briefly.
            // Permit staging cleanup at once, while denying readers/writers.
            .share_mode(FILE_SHARE_DELETE.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path)?;
        ensure!(
            file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "reparse point rejected in staging area"
        );
        check_handle(&file, &path)?;
        self.record_top_level(rel_file);
        Ok(file)
    }
}

/// Windows Cloud Files reparse tag family (`IO_REPARSE_TAG_CLOUD`..`CLOUD_F`).
/// Bit 31 (`Microsoft`) = 1, bit 29 (`NameSurrogate`) = 0: never redirects path
/// resolution like symlinks (`0xA000_000C`) or junctions (`0xA000_0003`).
const IO_REPARSE_TAG_CLOUD_MASK: u32 = 0xFFFF_0FFF;
const IO_REPARSE_TAG_CLOUD_BASE: u32 = 0x9000_001A;
const REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;

pub(crate) fn is_allowed_cloud_reparse_tag(tag: u32) -> bool {
    (tag & REPARSE_TAG_NAME_SURROGATE) == 0
        && (tag & IO_REPARSE_TAG_CLOUD_MASK) == IO_REPARSE_TAG_CLOUD_BASE
}

fn query_reparse_tag(file: &File) -> Result<Option<u32>> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: `file` is an open handle and `info` matches `FileAttributeTagInfo`.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )?;
    }
    if (info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
        Ok(None)
    } else {
        Ok(Some(info.ReparseTag))
    }
}

fn file_identity(file: &File) -> Result<(u32, u32, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is an open disk handle and `info` is a valid out struct.
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

fn verify_reparse_metadata(path: &Path, allow_cloud_reparse: bool) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
        return Ok(meta);
    }
    ensure!(
        allow_cloud_reparse,
        "reparse path is not an ordinary file path"
    );
    // Attribute-only probe (`FILE_READ_ATTRIBUTES`) with
    // `FILE_FLAG_OPEN_REPARSE_POINT` satisfies `NtQueryInformationFile`
    // (`FileAttributeTagInfo`) without requesting `FILE_READ_DATA` or
    // hydrating online-only OneDrive placeholders.
    let probe = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .custom_flags(
            FILE_FLAG_BACKUP_SEMANTICS.0
                | FILE_FLAG_OPEN_REPARSE_POINT.0
                | SECURITY_SQOS_PRESENT.0
                | SECURITY_ANONYMOUS.0,
        )
        .open(path)?;
    if let Some(tag) = query_reparse_tag(&probe)? {
        ensure!(
            is_allowed_cloud_reparse_tag(tag),
            "reparse path is not an allowed cloud file path"
        );
    }
    check_handle(&probe, path)?;
    Ok(meta)
}

fn open_ordinary_dir(path: &Path, allow_cloud_reparse: bool) -> Result<File> {
    let share = if allow_cloud_reparse {
        FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0
    } else {
        FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0
    };
    let handle = OpenOptions::new()
        .read(true)
        .share_mode(share)
        .custom_flags(
            FILE_FLAG_BACKUP_SEMANTICS.0
                | FILE_FLAG_OPEN_REPARSE_POINT.0
                | SECURITY_SQOS_PRESENT.0
                | SECURITY_ANONYMOUS.0,
        )
        .open(path)?;
    let meta = handle.metadata()?;
    ensure!(meta.is_dir(), "ordinary directory required");
    if let Some(tag) = query_reparse_tag(&handle)? {
        ensure!(
            allow_cloud_reparse && is_allowed_cloud_reparse_tag(tag),
            "ordinary directory required"
        );
    }
    check_handle(&handle, path)?;
    Ok(handle)
}

fn open_verified_readable_file(path: &Path, share_mode: u32) -> Result<(File, u64)> {
    let probe = OpenOptions::new()
        .read(true)
        .share_mode(share_mode)
        .custom_flags(
            FILE_FLAG_OPEN_REPARSE_POINT.0
                | FILE_FLAG_SEQUENTIAL_SCAN.0
                | SECURITY_SQOS_PRESENT.0
                | SECURITY_ANONYMOUS.0,
        )
        .open(path)?;
    let probe_meta = probe.metadata()?;
    ensure!(probe_meta.is_file(), "ordinary file required");
    let Some(tag) = query_reparse_tag(&probe)? else {
        check_handle(&probe, path)?;
        return Ok((probe, probe_meta.len()));
    };
    ensure!(is_allowed_cloud_reparse_tag(tag), "ordinary file required");
    check_handle(&probe, path)?;
    let probe_id = file_identity(&probe)?;

    // Hold `probe` open while opening the data handle without
    // `FILE_FLAG_OPEN_REPARSE_POINT` so `cldflt.sys` attaches for transparent
    // hydration on `ReadFile`, then pin both handles to the exact NTFS File ID.
    let data = OpenOptions::new()
        .read(true)
        .share_mode(share_mode)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN.0 | SECURITY_SQOS_PRESENT.0 | SECURITY_ANONYMOUS.0)
        .open(path)?;
    let data_meta = data.metadata()?;
    ensure!(data_meta.is_file(), "ordinary file required");
    if let Some(data_tag) = query_reparse_tag(&data)? {
        ensure!(
            is_allowed_cloud_reparse_tag(data_tag),
            "ordinary file required"
        );
    }
    ensure!(
        file_identity(&data)? == probe_id,
        "opened file identity changed"
    );
    check_handle(&data, path)?;
    drop(probe);
    Ok((data, data_meta.len()))
}

fn checked_local_path(path: &Path, allow_cloud_reparse: bool) -> Result<()> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        anyhow::bail!("absolute local drive path required");
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        anyhow::bail!("local drive path required");
    };
    ensure!(
        components.next() == Some(Component::RootDir)
            && components
                .all(|c| matches!(c,Component::Normal(n) if n.to_str().is_some_and(valid_name))),
        "invalid local path component"
    );
    let drive = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
    // SAFETY: the root name is an absolute, NUL-terminated local drive root.
    let kind = unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) };
    ensure!(matches!(kind, 2 | 3 | 6), "local ordinary storage required");
    for part in path.ancestors() {
        verify_reparse_metadata(part, allow_cloud_reparse)?;
    }
    Ok(())
}

fn check_handle(file: &File, path: &Path) -> Result<()> {
    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: the borrowed file stays open throughout both name queries. The
    // second call receives a fully allocated buffer of the reported length.
    let actual = unsafe {
        ensure!(
            GetFileType(handle) == FILE_TYPE_DISK,
            "ordinary disk file required"
        );
        let length = GetFinalPathNameByHandleW(handle, &mut [], FILE_NAME_NORMALIZED);
        ensure!(
            (1..=32768).contains(&length),
            "cannot validate opened file path"
        );
        let mut name = vec![0; length as usize];
        let count = GetFinalPathNameByHandleW(handle, &mut name, FILE_NAME_NORMALIZED);
        ensure!(count != 0 && count < length, "opened file path changed");
        String::from_utf16(&name[..count as usize])?
    };
    let normalized = actual
        .strip_prefix(r"\\?\")
        .context("opened file is not a local drive path")?;
    let actual: Vec<_> = normalized.encode_utf16().collect();
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: query the long spelling of the supplied absolute path. Windows
    // routinely supplies a short TEMP path. Compare ordinally just as Windows
    // does, without resolving a directory junction in the expected spelling.
    unsafe {
        let length = GetLongPathNameW(PCWSTR(path.as_ptr()), None);
        ensure!(
            (1..=32768).contains(&length),
            "cannot validate local file spelling"
        );
        let mut expected = vec![0; length as usize];
        let count = GetLongPathNameW(PCWSTR(path.as_ptr()), Some(&mut expected));
        ensure!(
            count != 0
                && count < length
                && CompareStringOrdinal(&actual, &expected[..count as usize], true) == CSTR_EQUAL,
            "opened file resolves to another location"
        );
    }
    Ok(())
}

fn open_source_file(path: &Path, rel_name: String, total: &mut u64) -> Result<SourceFile> {
    // Keep one verified handle from validation to EOF. No write/delete sharing
    // while streaming, and never follow name-surrogate reparse points.
    let (file, size) = open_verified_readable_file(path, FILE_SHARE_READ.0)?;
    ensure!(size <= MAX_BYTES - *total, "file byte limit exceeded");
    *total += size;
    Ok(SourceFile {
        item: FileItem {
            name: rel_name,
            size,
        },
        file,
    })
}

fn collect_directory(
    dir_path: &Path,
    rel_prefix: &str,
    depth: usize,
    total: &mut u64,
    batch: &mut SourceBatch,
) -> Result<()> {
    ensure!(depth <= MAX_PATH_DEPTH, "directory nesting exceeds limit");
    let _dir_guard = open_ordinary_dir(dir_path, true)?;

    let mut entries = Vec::new();
    for entry in fs::read_dir(dir_path)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid UTF-8 file name"))?;
        ensure!(valid_name(&name), "invalid clipboard entry name");
        entries.push((name, entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    if entries.is_empty() {
        ensure!(
            batch.directories.len().saturating_add(batch.files.len()) < MAX_FILES,
            "clipboard file entry count exceeds limit"
        );
        batch.directories.push(rel_prefix.to_owned());
        return Ok(());
    }

    for (child_name, child_path) in entries {
        let sym = verify_reparse_metadata(&child_path, true)?;
        let child_rel = format!("{rel_prefix}/{child_name}");
        if sym.is_dir() {
            collect_directory(&child_path, &child_rel, depth + 1, total, batch)?;
        } else if sym.is_file() {
            ensure!(depth < MAX_PATH_DEPTH, "directory nesting exceeds limit");
            ensure!(
                batch.directories.len().saturating_add(batch.files.len()) < MAX_FILES,
                "clipboard file entry count exceeds limit"
            );
            let source = open_source_file(&child_path, child_rel, total)?;
            batch.files.push(source);
        } else {
            bail!("ordinary file or directory required");
        }
    }

    Ok(())
}

pub(crate) fn sources(paths: Vec<PathBuf>) -> Result<SourceBatch> {
    ensure!(
        (1..=MAX_FILES).contains(&paths.len()),
        "invalid clipboard file count"
    );
    let mut batch = SourceBatch {
        directories: Vec::new(),
        files: Vec::new(),
    };
    let mut total = 0;
    for path in paths {
        checked_local_path(&path, true)?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid file name")?
            .to_owned();
        ensure!(valid_name(&name), "invalid clipboard file name");
        let sym = verify_reparse_metadata(&path, true)?;
        if sym.is_dir() {
            collect_directory(&path, &name, 1, &mut total, &mut batch)?;
        } else if sym.is_file() {
            ensure!(
                batch.directories.len().saturating_add(batch.files.len()) < MAX_FILES,
                "clipboard file entry count exceeds limit"
            );
            let source = open_source_file(&path, name, &mut total)?;
            batch.files.push(source);
        } else {
            bail!("ordinary file or directory required");
        }
    }
    Manifest::Files {
        directories: batch.directories.clone(),
        files: batch.files.iter().map(|f| f.item.clone()).collect(),
    }
    .validate()?;
    Ok(batch)
}

pub(crate) fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().collect()
}

const SAFE_VIRTUAL_ATTRS: u32 = FILE_ATTRIBUTE_READONLY.0
    | FILE_ATTRIBUTE_HIDDEN.0
    | FILE_ATTRIBUTE_DIRECTORY.0
    | FILE_ATTRIBUTE_ARCHIVE.0
    | FILE_ATTRIBUTE_NORMAL.0;

fn collect_virtual_directory(
    dir_path: &Path,
    rel_prefix: &str,
    depth: usize,
    entries: &mut Vec<VirtualFileEntry>,
    paths: &mut Vec<Option<PathBuf>>,
    seen_case: &mut HashSet<String>,
) -> Result<()> {
    ensure!(depth <= MAX_PATH_DEPTH, "directory nesting exceeds limit");
    ensure!(
        entries.len() < MAX_VIRTUAL_FILES,
        "clipboard virtual file count exceeds limit"
    );
    ensure!(
        rel_prefix.encode_utf16().count() < 260,
        "virtual directory path exceeds Win32 descriptor limit"
    );
    let _dir_guard = open_ordinary_dir(dir_path, true)?;
    let dir_meta = fs::symlink_metadata(dir_path)?;
    ensure!(
        seen_case.insert(rel_prefix.to_uppercase()),
        "duplicate virtual directory path"
    );
    entries.push(VirtualFileEntry {
        rel_path: rel_prefix.to_owned(),
        is_dir: true,
        size: 0,
        modified_filetime: dir_meta.last_write_time(),
        attributes: (dir_meta.file_attributes() & SAFE_VIRTUAL_ATTRS) | FILE_ATTRIBUTE_DIRECTORY.0,
    });
    paths.push(None);

    let mut children = Vec::new();
    for entry in fs::read_dir(dir_path)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid UTF-8 file name"))?;
        ensure!(valid_name(&name), "invalid clipboard entry name");
        children.push((name, entry.path()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (child_name, child_path) in children {
        let sym = verify_reparse_metadata(&child_path, true)?;
        let child_rel = format!("{rel_prefix}/{child_name}");
        ensure!(
            child_rel.encode_utf16().count() < 260,
            "virtual path exceeds Win32 descriptor limit"
        );
        if sym.is_dir() {
            collect_virtual_directory(
                &child_path,
                &child_rel,
                depth + 1,
                entries,
                paths,
                seen_case,
            )?;
        } else if sym.is_file() {
            ensure!(depth < MAX_PATH_DEPTH, "directory nesting exceeds limit");
            ensure!(
                entries.len() < MAX_VIRTUAL_FILES,
                "clipboard virtual file count exceeds limit"
            );
            let size = sym.len();
            ensure!(
                size <= MAX_VIRTUAL_FILE_BYTES,
                "virtual file size exceeds limit"
            );
            ensure!(
                seen_case.insert(child_rel.to_uppercase()),
                "duplicate virtual file path"
            );
            entries.push(VirtualFileEntry {
                rel_path: child_rel,
                is_dir: false,
                size,
                modified_filetime: sym.last_write_time(),
                attributes: (sym.file_attributes() & SAFE_VIRTUAL_ATTRS)
                    & !FILE_ATTRIBUTE_DIRECTORY.0,
            });
            paths.push(Some(child_path));
        } else {
            bail!("ordinary file or directory required");
        }
    }

    Ok(())
}

/// Inspects local clipboard `CF_HDROP` paths and collects metadata-only virtual
/// file descriptors without reading any file contents.
pub(crate) fn describe_virtual_sources(
    source_paths: &[PathBuf],
) -> Result<(Vec<VirtualFileEntry>, Vec<Option<PathBuf>>)> {
    ensure!(
        (1..=MAX_VIRTUAL_FILES).contains(&source_paths.len()),
        "invalid clipboard virtual file count"
    );
    let mut entries = Vec::new();
    let mut paths = Vec::new();
    let mut seen_case = HashSet::new();

    for path in source_paths {
        checked_local_path(path, true)?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid file name")?
            .to_owned();
        ensure!(valid_name(&name), "invalid clipboard file name");
        let sym = verify_reparse_metadata(path, true)?;
        if sym.is_dir() {
            collect_virtual_directory(path, &name, 1, &mut entries, &mut paths, &mut seen_case)?;
        } else if sym.is_file() {
            ensure!(
                entries.len() < MAX_VIRTUAL_FILES,
                "clipboard virtual file count exceeds limit"
            );
            let size = sym.len();
            ensure!(
                size <= MAX_VIRTUAL_FILE_BYTES,
                "virtual file size exceeds limit"
            );
            ensure!(
                seen_case.insert(name.to_uppercase()),
                "duplicate virtual file name"
            );
            entries.push(VirtualFileEntry {
                rel_path: name,
                is_dir: false,
                size,
                modified_filetime: sym.last_write_time(),
                attributes: (sym.file_attributes() & SAFE_VIRTUAL_ATTRS)
                    & !FILE_ATTRIBUTE_DIRECTORY.0,
            });
            paths.push(Some(path.clone()));
        } else {
            bail!("ordinary file or directory required");
        }
    }

    Ok((entries, paths))
}

/// Opens a previously offered local file on demand for streaming from `offset`,
/// re-verifying local disk ownership, rejecting name-surrogate reparse points,
/// and pinning OneDrive Cloud Files handles to the verified NTFS File ID.
pub(crate) fn open_verified_virtual_file(path: &Path, offset: u64) -> Result<(File, u64)> {
    checked_local_path(path, true)?;
    let (mut file, size) = open_verified_readable_file(
        path,
        FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0,
    )?;
    ensure!(
        size <= MAX_VIRTUAL_FILE_BYTES && offset <= size,
        "virtual file offset out of range"
    );
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    Ok((file, size - offset))
}
