use super::*;
use std::{fs, fs::OpenOptions, os::windows::fs::OpenOptionsExt, path::PathBuf};
use windows::Win32::System::{
    IO::DeviceIoControl, Ioctl::FSCTL_SET_REPARSE_POINT, SystemServices::IO_REPARSE_TAG_MOUNT_POINT,
};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("AnyRemote-Preparation-{}", uuid().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        // Only fixed entries in this fresh test directory; never recurse through
        // a reparse point or enumerate unrelated paths for deletion.
        let _ = fs::remove_dir(self.path("alias"));
        for name in ["receipt.json", "renamed.json", "external.json"] {
            let _ = fs::remove_file(self.path(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn preparation(deadline: u64) -> InputPreparation {
    InputPreparation {
        run_id: "142e5db4-e2bf-4ef4-91a8-7ff1e6335603".into(),
        generation: 1,
        host: anyremote_windows_session::ProcessIdentity {
            pid: 2,
            creation_time_100ns: 3,
            session: anyremote_windows_session::SessionIdentity {
                session_id: 1,
                user_sid: "S-1-5-21-1".into(),
                authentication_id: 4,
                logon_time_100ns: 5,
            },
        },
        activate_by_tick_ms: deadline,
    }
}

fn writer(path: &Path) -> File {
    // Exactly H's existing-file write access and sharing; S retains only READ.
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .unwrap()
}

#[test]
fn retained_reader_accepts_live_host_writer_and_rewinds_without_reopening() {
    let directory = Directory::new();
    let path = directory.path("receipt.json");
    // The tests inherit their own temporary directory's ACL; production uses
    // the same creation site with S's explicit SY/BA/target-writer descriptor.
    let mut receipt = PreparationReceipt::create_file(&path, None).unwrap();
    let mut host = writer(&path);
    host.write_all(&serde_json::to_vec(&preparation(100)).unwrap())
        .unwrap();
    host.flush().unwrap();
    host.sync_all().unwrap();
    assert_eq!(receipt.read().unwrap().activate_by_tick_ms, 100);
    assert_eq!(receipt.read().unwrap().activate_by_tick_ms, 100);
    host.seek(SeekFrom::Start(0)).unwrap();
    host.set_len(0).unwrap();
    host.write_all(&serde_json::to_vec(&preparation(200)).unwrap())
        .unwrap();
    host.sync_all().unwrap();
    assert_eq!(receipt.read().unwrap().activate_by_tick_ms, 200);
}

#[test]
fn retained_file_cannot_be_deleted_renamed_or_replaced() {
    let directory = Directory::new();
    let path = directory.path("receipt.json");
    let mut receipt = PreparationReceipt::create_file(&path, None).unwrap();
    {
        let mut host = writer(&path);
        host.write_all(&serde_json::to_vec(&preparation(300)).unwrap())
            .unwrap();
        host.sync_all().unwrap();
    }
    assert_eq!(
        fs::remove_file(&path).unwrap_err().raw_os_error(),
        Some(ERROR_SHARING_VIOLATION.0 as i32)
    );
    assert_eq!(
        fs::rename(&path, directory.path("renamed.json"))
            .unwrap_err()
            .raw_os_error(),
        Some(ERROR_SHARING_VIOLATION.0 as i32)
    );
    assert!(PreparationReceipt::create_file(&path, None).is_err());
    fs::write(
        directory.path("external.json"),
        serde_json::to_vec(&preparation(999)).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt.read().unwrap().activate_by_tick_ms, 300);
    assert_eq!(
        serde_json::from_slice::<InputPreparation>(
            &fs::read(directory.path("external.json")).unwrap()
        )
        .unwrap()
        .activate_by_tick_ms,
        999
    );
    drop(receipt);
    // Prove the earlier refusal came from the retained lifetime, not a false path.
    fs::rename(&path, directory.path("renamed.json")).unwrap();
}

#[test]
fn untrusted_contents_are_bounded_and_never_resolved_as_an_external_path() {
    let directory = Directory::new();
    let path = directory.path("receipt.json");
    let mut receipt = PreparationReceipt::create_file(&path, None).unwrap();
    assert!(receipt.read().is_err());
    let external = directory.path("external.json");
    let expected = serde_json::to_vec(&preparation(999)).unwrap();
    fs::write(&external, &expected).unwrap();
    for invalid in [
        b"{".to_vec(),
        serde_json::to_vec(&serde_json::json!({"path":external})).unwrap(),
        vec![b' '; LIMIT + 1],
    ] {
        let mut host = writer(&path);
        host.write_all(&invalid).unwrap();
        host.sync_all().unwrap();
        assert!(receipt.read().is_err());
        assert_eq!(fs::read(&external).unwrap(), expected);
    }
}

fn junction(path: &Path, target: &Path) {
    fs::create_dir(path).unwrap();
    let text = wide(path).unwrap();
    // SAFETY: this fresh empty test directory is opened as the reparse object.
    let handle = Handle(unsafe {
        CreateFileW(
            PCWSTR(text.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .unwrap()
    });
    let print: Vec<u16> = target.as_os_str().encode_wide().collect();
    let substitute: Vec<u16> = "\\??\\"
        .encode_utf16()
        .chain(print.iter().copied())
        .collect();
    let substitute_bytes = u16::try_from(substitute.len() * 2).unwrap();
    let print_bytes = u16::try_from(print.len() * 2).unwrap();
    let data_length = 8 + substitute_bytes + 2 + print_bytes + 2;
    let mut data = Vec::new();
    data.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    for value in [
        data_length,
        0,
        0,
        substitute_bytes,
        substitute_bytes + 2,
        print_bytes,
    ] {
        data.extend(value.to_le_bytes());
    }
    for unit in substitute
        .into_iter()
        .chain(Some(0))
        .chain(print)
        .chain(Some(0))
    {
        data.extend(unit.to_le_bytes());
    }
    let mut returned = 0;
    // SAFETY: the buffer is the documented mount-point REPARSE_DATA_BUFFER;
    // both paths are newly allocated test directories. No privilege or shell.
    unsafe {
        DeviceIoControl(
            handle.0,
            FSCTL_SET_REPARSE_POINT,
            Some(data.as_ptr().cast()),
            u32::try_from(data.len()).unwrap(),
            None,
            0,
            Some(&mut returned),
            None,
        )
        .unwrap();
    }
}

#[test]
fn reparse_ancestor_is_rejected_before_opening_external_receipt() {
    let directory = Directory::new();
    let external = Directory::new();
    let bytes = serde_json::to_vec(&preparation(999)).unwrap();
    fs::write(external.path("receipt.json"), &bytes).unwrap();
    junction(&directory.path("alias"), &external.0);
    let error =
        PreparationReceipt::create(&directory.path("alias").join("receipt.json"), "S-1-5-18")
            .err()
            .expect("reparse ancestor must fail before creating/opening a receipt");
    assert!(
        error
            .to_string()
            .contains("reparse/unreadable installation path")
    );
    assert_eq!(fs::read(external.path("receipt.json")).unwrap(), bytes);
}
