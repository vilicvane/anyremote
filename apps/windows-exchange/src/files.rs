use anyhow::{Context, Result, ensure};
use anyremote_session::exchange::{FileItem, MAX_BYTES, MAX_FILES, Manifest, valid_name};
use std::{
    fs::{self, File, OpenOptions},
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

/// A clipboard recipient publishes the paths only after every item, digest
/// and stream FIN has been verified. Dropping an unpublished batch rolls back.
pub(crate) struct Staged {
    // Hold the directory itself without delete/write sharing while creating
    // the batch. It cannot be renamed or converted to a reparse point.
    _directory_handle: File,
    pub directory: tempfile::TempDir,
    pub paths: Vec<PathBuf>,
}
impl Staged {
    pub fn new() -> Result<Self> {
        let root = std::env::temp_dir();
        checked_local_path(&root)?;
        let directory = tempfile::Builder::new()
            .prefix("AnyRemote-")
            .tempdir_in(root)?;
        let handle = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(directory.path())?;
        ensure!(
            handle.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "invalid clipboard staging directory"
        );
        check_handle(&handle, directory.path())?;
        Ok(Self {
            _directory_handle: handle,
            directory,
            paths: Vec::new(),
        })
    }
    pub fn create(&mut self, name: &str) -> Result<File> {
        ensure!(valid_name(name), "invalid clipboard file name");
        let path = self.directory.path().join(name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            // A cancelled Tokio write can still hold the handle briefly.
            // Permit staging cleanup at once, while denying readers/writers.
            .share_mode(FILE_SHARE_DELETE.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path)?;
        check_handle(&file, &path)?;
        self.paths.push(path);
        Ok(file)
    }
}

fn checked_local_path(path: &Path) -> Result<()> {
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
        let metadata = fs::symlink_metadata(part)?;
        ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "reparse path is not an ordinary file path"
        );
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

pub(crate) fn sources(paths: Vec<PathBuf>) -> Result<Vec<SourceFile>> {
    ensure!(
        (1..=MAX_FILES).contains(&paths.len()),
        "invalid clipboard file count"
    );
    let mut files = Vec::with_capacity(paths.len());
    let mut total = 0;
    for path in paths {
        checked_local_path(&path)?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid file name")?
            .to_owned();
        ensure!(valid_name(&name), "invalid clipboard file name");
        // Keep one handle from validation to EOF. No write/delete sharing
        // while streaming, and never follow a reparse point at the final name.
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0 | FILE_FLAG_SEQUENTIAL_SCAN.0)
            .open(&path)?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "ordinary file required"
        );
        check_handle(&file, &path)?;
        let size = metadata.len();
        ensure!(size <= MAX_BYTES - total, "file byte limit exceeded");
        total += size;
        files.push(SourceFile {
            item: FileItem { name, size },
            file,
        });
    }
    Manifest::Files {
        files: files.iter().map(|f| f.item.clone()).collect(),
    }
    .validate()?;
    Ok(files)
}

pub(crate) fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().collect()
}
