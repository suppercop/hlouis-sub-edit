//! Confirmation-time identity for Export targets. Save uses its separate byte-based `DiskStamp`.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::{
    AtomicPublication, AutosaveError, SaveLockGuard, classify_io_err,
    write_atomic_inner_with_guard, write_atomic_with_publication,
};

type FileIdentity = (u64, [u8; 16]);

#[derive(Debug, PartialEq, Eq)]
struct Version {
    identity: FileIdentity,
    len: u64,
    last_write: SystemTime,
}

#[derive(Debug)]
struct ObservedTarget {
    file: File,
    version: Version,
    readonly: bool,
}

#[derive(Debug)]
struct ConfirmedTarget {
    // Pin the object so a recycled file ID cannot match even after several replacements.
    // The handle shares reads, writes and deletion; it does not reserve the destination.
    _keepalive: File,
    version: Version,
}

/// The exact pathname and version presented for an Export overwrite or new-file choice.
///
/// This protects cooperating publishers that atomically replace the target. It does not prove
/// the contents are equal after a same-object edit that preserves both length and last-write time.
#[derive(Clone, Debug)]
pub struct ExportDestination {
    path: PathBuf,
    expected: Option<Arc<ConfirmedTarget>>,
}

/// A checked Export could not publish bytes to the authorized destination.
#[derive(Debug, thiserror::Error)]
pub enum ExportPublishError {
    /// Another cooperating writer already holds the destination reservation.
    #[error("another window is saving this file")]
    Busy,
    /// The path no longer refers to the object/version the user chose.
    #[error("the export destination changed on disk")]
    Changed,
    /// A path, access, identity or durable writer operation failed.
    #[error(transparent)]
    Io(#[from] AutosaveError),
}

impl ExportPublishError {
    /// Returns `true` when the underlying failure is a Windows sharing or lock violation
    /// (`ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION`).
    #[must_use]
    pub const fn is_sharing_violation(&self) -> bool {
        matches!(self, Self::Io(err) if err.is_sharing_violation())
    }
}

impl ExportDestination {
    /// Observes the destination once; call this before asking permission to replace it.
    ///
    /// # Errors
    /// Returns an I/O error if the path exists but is unreadable or cannot be identified.
    pub fn capture(path: &Path) -> Result<Self, AutosaveError> {
        let expected = observe(path)
            .map_err(|err| classify_io_err(path.to_path_buf(), err))?
            .map(|target| {
                Arc::new(ConfirmedTarget {
                    _keepalive: target.file,
                    version: target.version,
                })
            });
        Ok(Self {
            path: path.to_path_buf(),
            expected,
        })
    }

    /// Returns the exact pathname observed at confirmation.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns whether the target existed when the choice was made.
    #[must_use]
    pub const fn existed(&self) -> bool {
        self.expected.is_some()
    }

    /// Stages and syncs bytes, then reserves and checks the destination just before replacement.
    ///
    /// # Errors
    /// Returns busy, changed, or a classified I/O error. It never reauthorizes a newer target.
    pub fn publish(&self, bytes: &[u8]) -> Result<(), ExportPublishError> {
        let path = self.path();
        if self.expected.is_none() {
            // No separate destination lock or second open is needed for an absent target:
            // the same-directory, no-replace rename is the conflict check.
            return write_atomic_with_publication(path, bytes, AtomicPublication::NoReplace)
                .map_err(|err| match err {
                    AutosaveError::DestinationAppeared { .. } => ExportPublishError::Changed,
                    other => ExportPublishError::Io(other),
                });
        }
        write_atomic_inner_with_guard(
            path,
            bytes,
            false,
            true,
            false,
            AtomicPublication::Replace,
            || {
                let Some(guard) = SaveLockGuard::try_acquire_destination(path)? else {
                    return Err(ExportPublishError::Busy);
                };
                let current =
                    observe(path).map_err(|err| classify_io_err(path.to_path_buf(), err))?;
                if self.expected.as_ref().map(|v| &v.version)
                    != current.as_ref().map(|v| &v.version)
                {
                    return Err(ExportPublishError::Changed);
                }
                if current.as_ref().is_some_and(|v| v.readonly) {
                    return Err(AutosaveError::ReadOnlyTarget {
                        path: path.to_path_buf(),
                        source: io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "target is read-only",
                        ),
                    }
                    .into());
                }
                // Keep both the reservation and any newly opened handle alive across rename.
                Ok((guard, current))
            },
        )
        .map(|_| ())
    }
}

fn observe(path: &Path) -> io::Result<Option<ObservedTarget>> {
    let file = match open_target(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !is_regular(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "export destination is not a regular file",
        ));
    }
    let version = Version {
        identity: crate::ffi::export_file_identity(&file)?,
        len: meta.len(),
        last_write: meta.modified()?,
    };
    Ok(Some(ObservedTarget {
        file,
        version,
        readonly: meta.permissions().readonly(),
    }))
}

fn open_target(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn is_regular(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    meta.is_file() && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_destination_handle_does_not_have_content_read_access() {
        use std::io::Read as _;

        struct OwnedFixture(PathBuf);
        impl Drop for OwnedFixture {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }

        let id = crate::TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("core01-attributes-{}-{id}.ass", std::process::id()));
        let seed = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("new fixture");
        let fixture = OwnedFixture(path);
        std::io::Write::write_all(&mut &seed, b"synthetic").expect("fixture bytes");
        drop(seed);
        let path = &fixture.0;
        let mut file = open_target(path).expect("open for metadata only");
        assert!(file.metadata().expect("read attributes").len() > 0);
        let mut byte = [0];
        assert_eq!(
            file.read(&mut byte)
                .expect_err("no file content permission")
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
