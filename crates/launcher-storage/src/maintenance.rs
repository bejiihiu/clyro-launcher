//! Cross-process coordination for maintenance work.
//!
//! Garbage collection and relocation both mutate a storage root, so they share
//! one advisory lock file. Transactions use a different lock: one per
//! installation, so two installations can still commit at the same time while
//! only one commit per installation is possible.
//!
//! The locks are advisory by design. The OS releases them when the process dies,
//! which is what makes crash recovery tractable; the journal and the database
//! row are the durable record of what was happening.

use std::path::{Path, PathBuf};

use launcher_utils::FileLock;

use crate::error::StorageError;
use crate::roots::StorageConfig;

/// Directory under the data root that holds maintenance lock files.
pub const LOCKS_DIR: &str = ".locks";

/// File name of the shared GC/relocation lock.
pub const MAINTENANCE_LOCK_FILE: &str = "maintenance.lock";

/// Longest token we accept for an installation, instance or transaction name.
pub const MAX_TOKEN_LEN: usize = 128;

/// Path of the shared maintenance lock for a data root.
pub fn maintenance_lock_path(data_root: impl AsRef<Path>) -> PathBuf {
    data_root
        .as_ref()
        .join(LOCKS_DIR)
        .join(MAINTENANCE_LOCK_FILE)
}

/// Try to take the shared maintenance lock.
///
/// `exclusive` is used by GC apply and relocation. Plan/preflight callers use a
/// shared lock so they can read while another planner runs, but they still get
/// rejected while a writer holds it.
pub(crate) async fn try_maintenance_lock(
    data_root: &Path,
    exclusive: bool,
) -> Result<FileLock, StorageError> {
    let path = maintenance_lock_path(data_root);
    let guard = if exclusive {
        FileLock::try_acquire_exclusive_async(&path).await?
    } else {
        let path = path.clone();
        tokio::task::spawn_blocking(move || FileLock::try_acquire_shared(&path))
            .await
            .map_err(|error| {
                StorageError::Utils(launcher_utils::UtilsError::Join(error.to_string()))
            })??
    };
    guard.ok_or_else(|| StorageError::Locked {
        resource: path.display().to_string(),
        reason: if exclusive {
            "another garbage collection or relocation is running".to_owned()
        } else {
            "a maintenance writer is running".to_owned()
        },
    })
}

/// True when somebody holds an exclusive lock on an existing lock file.
///
/// The probe takes a shared lock and releases it immediately. A missing file is
/// not a held lock; acquiring would create it, so existence is checked first.
pub(crate) fn lock_is_held(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    match FileLock::try_acquire_shared(path) {
        Ok(Some(guard)) => {
            let _ = guard.release();
            false
        }
        Ok(None) => true,
        // a permission problem is treated as held: better to keep bytes than
        // delete something another process might be using
        Err(_) => true,
    }
}

/// Validate one safe path token used in a journal, lock or staging name.
pub(crate) fn validate_token(label: &str, value: &str, max_len: usize) -> Result<(), StorageError> {
    if value.is_empty() {
        return Err(StorageError::InvalidPath {
            path: label.to_owned(),
            reason: "value is empty".to_owned(),
        });
    }
    if value.len() > max_len {
        return Err(StorageError::InvalidPath {
            path: value.to_owned(),
            reason: format!("{label} is longer than {max_len} bytes"),
        });
    }
    if !value.is_ascii() {
        return Err(StorageError::InvalidPath {
            path: value.to_owned(),
            reason: format!("{label} must be ASCII"),
        });
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return Err(StorageError::InvalidPath {
            path: label.to_owned(),
            reason: "value is empty".to_owned(),
        });
    };
    if !first.is_ascii_alphanumeric() && first != '_' {
        return Err(StorageError::InvalidPath {
            path: value.to_owned(),
            reason: format!("{label} must start with a letter, digit or underscore"),
        });
    }
    if let Some(bad) = chars.find(|character| {
        !(character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
    }) {
        return Err(StorageError::InvalidPath {
            path: value.to_owned(),
            reason: format!("{label} contains `{bad}`"),
        });
    }
    Ok(())
}

/// Require an absolute, non-empty root path.
pub(crate) fn absolute_root(path: &Path) -> Result<PathBuf, StorageError> {
    if path.as_os_str().is_empty() {
        return Err(StorageError::InvalidRoot {
            root: String::new(),
            reason: "path is empty".to_owned(),
        });
    }
    if !path.is_absolute() {
        return Err(StorageError::InvalidRoot {
            root: path.display().to_string(),
            reason: "path must be absolute".to_owned(),
        });
    }
    Ok(path.to_path_buf())
}

/// Enabled `Instances` roots from a config, falling back to the default layout.
pub(crate) fn instance_roots(config: &StorageConfig) -> Vec<PathBuf> {
    config
        .ordered_roots(launcher_db::StorageCategory::Instances)
        .into_iter()
        .map(|root| root.path.clone())
        .collect()
}

/// A short collision-resistant suffix for temporary names.
pub(crate) fn short_suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_reject_traversal_and_separators() {
        assert!(validate_token("installation", "install-1", MAX_TOKEN_LEN).is_ok());
        assert!(validate_token("installation", "../escape", MAX_TOKEN_LEN).is_err());
        assert!(validate_token("installation", "a\\b", MAX_TOKEN_LEN).is_err());
        assert!(validate_token("installation", "", MAX_TOKEN_LEN).is_err());
        assert!(validate_token("installation", "a\nb", MAX_TOKEN_LEN).is_err());
    }

    #[test]
    fn maintenance_lock_path_is_under_the_data_root() {
        let path = maintenance_lock_path("C:/data");
        assert!(path.ends_with(".locks/maintenance.lock"));
    }

    #[test]
    fn held_lock_is_detected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.lock");
        assert!(!lock_is_held(&path));
        let guard = FileLock::acquire_exclusive(&path).expect("lock");
        assert!(lock_is_held(&path));
        drop(guard);
        assert!(!lock_is_held(&path));
    }
}
