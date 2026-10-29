//! One retained read handle for H's untrusted preparation timing receipt.
use super::*;
use crate::control_model::InputPreparation;
use std::{
    io::{Seek, SeekFrom},
    os::windows::{fs::MetadataExt, io::AsRawHandle},
};

const LIMIT: usize = 16 * 1024;

pub struct PreparationReceipt(File);

impl PreparationReceipt {
    pub fn create(path: &Path, writer_sid: &str) -> Result<Self> {
        no_reparse(path)?;
        protected(
            path.parent()
                .context("preparation receipt needs a protected parent")?,
        )?;
        // H may replace the bytes, never the file, its owner or its DACL.
        let descriptor = Descriptor::new(&format!(
            "O:SYG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;GW;;;{writer_sid})"
        ))?;
        Self::create_file(path, Some(&descriptor.attributes()))
    }

    fn create_file(path: &Path, security: Option<&SECURITY_ATTRIBUTES>) -> Result<Self> {
        let path = wide(path)?;
        // SAFETY: CREATE_NEW cannot follow or replace an existing entry. S only
        // requests read access so H's FILE_SHARE_READ writer remains compatible.
        // Refusing DELETE sharing pins this original file until S drops it.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                security.map(std::ptr::from_ref),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )?
        };
        // SAFETY: the successful CreateFile call transferred this owned handle.
        let receipt = Self(unsafe { File::from_raw_handle(handle.0) });
        receipt.require_plain_file()?;
        Ok(receipt)
    }

    fn require_plain_file(&self) -> Result<()> {
        let handle = HANDLE(self.0.as_raw_handle());
        // SAFETY: the File retains this original read handle.
        let file_type = unsafe { GetFileType(handle) };
        ensure!(
            file_type == FILE_TYPE_DISK,
            "preparation receipt is not a disk file"
        );
        let metadata = self.0.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.file_attributes()
                    & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0)
                    == 0,
            "preparation receipt is not a plain file"
        );
        Ok(())
    }

    pub fn read(&mut self) -> Result<InputPreparation> {
        // No path is stored or reopened. A changed name cannot redirect S's read.
        self.require_plain_file()?;
        ensure!(
            self.0.metadata()?.len() <= LIMIT as u64,
            "preparation receipt exceeds limit"
        );
        self.0.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        (&mut self.0)
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= LIMIT,
            "preparation receipt grew beyond limit"
        );
        serde_json::from_slice(&bytes).context("invalid preparation receipt")
    }
}

#[cfg(test)]
mod tests;
