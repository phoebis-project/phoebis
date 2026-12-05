//! Process-exclusive lock on the data directory, held for the life of the `Store`.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::StoreError;

pub struct ProcessLock {
    // The file holds the lock until it is dropped, with the store.
    _file: File,
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join("lock")
}

pub fn acquire(dir: &Path) -> Result<ProcessLock, StoreError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path(dir))?;
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => StoreError::Locked,
        TryLockError::Error(error) => StoreError::Io(error),
    })?;
    Ok(ProcessLock { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_acquire_on_the_same_directory_answers_locked() {
        let dir = tempfile::tempdir().unwrap();
        let _first = acquire(dir.path()).unwrap();
        assert!(matches!(acquire(dir.path()), Err(StoreError::Locked)));
    }

    #[test]
    fn an_unwritable_directory_answers_the_io_error_not_locked() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = acquire(dir.path());
        let is_io_error = matches!(result, Err(StoreError::Io(_)));
        // Restored before the assertion so the temp directory can still be cleaned up on either outcome.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(is_io_error);
    }
}
