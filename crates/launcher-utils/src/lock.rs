//! Cross-process advisory file locks.
//!
//! One lock file per protected resource (instance, storage root, GC run). The
//! implementation is `fs4`, which maps to `flock(2)` on Unix and `LockFileEx`
//! on Windows. Locks are advisory, which is exactly what we want: every writer
//! in the launcher cooperates, and the OS still lets a human delete a broken
//! install if they insist.
//!
//! `fs4`'s async trait is still blocking under the hood, so the async helpers
//! here use `spawn_blocking` instead of pretending the syscall is cancellable.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use fs4::{FileExt, TryLockError};

use crate::error::{Result, UtilsError};

/// A held advisory lock. Dropping it releases the lock.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    /// Take an exclusive lock, waiting until it is available.
    pub fn acquire_exclusive(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = open_lock_file(path)?;
        FileExt::lock(&file).map_err(|e| UtilsError::Lock {
            path: path.to_path_buf(),
            source: e,
        })?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    /// Take a shared lock, waiting until it is available.
    pub fn acquire_shared(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = open_lock_file(path)?;
        FileExt::lock_shared(&file).map_err(|e| UtilsError::Lock {
            path: path.to_path_buf(),
            source: e,
        })?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    /// Try an exclusive lock without waiting. `Ok(None)` means contended.
    pub fn try_acquire_exclusive(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let path = path.as_ref();
        let file = open_lock_file(path)?;
        match FileExt::try_lock(&file) {
            Ok(()) => Ok(Some(Self {
                file,
                path: path.to_path_buf(),
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(UtilsError::Lock {
                path: path.to_path_buf(),
                source: error,
            }),
        }
    }

    /// Try a shared lock without waiting. `Ok(None)` means contended.
    pub fn try_acquire_shared(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let path = path.as_ref();
        let file = open_lock_file(path)?;
        match FileExt::try_lock_shared(&file) {
            Ok(()) => Ok(Some(Self {
                file,
                path: path.to_path_buf(),
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(UtilsError::Lock {
                path: path.to_path_buf(),
                source: error,
            }),
        }
    }

    /// Lock file location.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Release explicitly instead of relying on drop.
    pub fn release(self) -> Result<()> {
        FileExt::unlock(&self.file).map_err(|e| UtilsError::Lock {
            path: self.path.clone(),
            source: e,
        })
    }

    /// Acquire an exclusive lock without blocking the async runtime.
    pub async fn acquire_exclusive_async(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || Self::acquire_exclusive(path))
            .await
            .map_err(|error| UtilsError::Join(error.to_string()))?
    }

    /// Acquire a shared lock without blocking the async runtime.
    pub async fn acquire_shared_async(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || Self::acquire_shared(path))
            .await
            .map_err(|error| UtilsError::Join(error.to_string()))?
    }

    /// Non-blocking exclusive attempt on the blocking pool.
    pub async fn try_acquire_exclusive_async(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let path = path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || Self::try_acquire_exclusive(path))
            .await
            .map_err(|error| UtilsError::Join(error.to_string()))?
    }
}

fn open_lock_file(path: &Path) -> Result<File> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|e| UtilsError::io(parent, e))?;
    }

    let created = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path);
    match created {
        Ok(file) => Ok(file),
        // a read-only lock file is still lockable; sharing a cache dir on a
        // read-only mount is a real scenario
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|e| UtilsError::Lock {
                path: path.to_path_buf(),
                source: e,
            }),
        Err(error) => Err(UtilsError::Lock {
            path: path.to_path_buf(),
            source: error,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_lock_is_contended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locks/instance.lock");

        let first = FileLock::acquire_exclusive(&path).unwrap();
        assert!(FileLock::try_acquire_exclusive(&path).unwrap().is_none());
        drop(first);

        let second = FileLock::try_acquire_exclusive(&path).unwrap();
        assert!(second.is_some());
    }

    #[test]
    fn shared_locks_coexist_but_block_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locks/shared.lock");

        let first = FileLock::acquire_shared(&path).unwrap();
        let second = FileLock::try_acquire_shared(&path).unwrap();
        assert!(second.is_some());
        assert!(FileLock::try_acquire_exclusive(&path).unwrap().is_none());

        drop(first);
        drop(second);
        assert!(FileLock::try_acquire_exclusive(&path).unwrap().is_some());
    }

    #[test]
    fn release_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locks/release.lock");
        let lock = FileLock::acquire_exclusive(&path).unwrap();
        assert_eq!(lock.path(), path.as_path());
        lock.release().unwrap();
        assert!(FileLock::try_acquire_exclusive(&path).unwrap().is_some());
    }

    #[tokio::test]
    async fn async_lock_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locks/async.lock");

        let lock = FileLock::acquire_exclusive_async(&path).await.unwrap();
        let contended = FileLock::try_acquire_exclusive_async(&path).await.unwrap();
        assert!(contended.is_none());
        drop(lock);

        let shared = FileLock::acquire_shared_async(&path).await.unwrap();
        drop(shared);
    }
}
