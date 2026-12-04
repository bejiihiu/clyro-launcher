//! Placing an immutable CAS object into an instance directory.
//!
//! Instance files are managed copies: the bytes come from the content store,
//! the destination is never shared as a writable inode with another instance
//! unless the caller explicitly asks for a hard link. Existing files with
//! different bytes are a conflict by default; replacing them is opt-in and is
//! rolled back if the new file does not verify.

use std::path::{Path, PathBuf};

use launcher_utils::{
    ContentHash, UtilsError, canonicalize_within, remove_file_retry, unique_temp_name, verify_file,
};
use tokio::task::JoinError;

use crate::cas::CasStore;
use crate::error::StorageError;
use crate::links::{LinkMethod, LinkPolicy, link_into};

/// What to do when the target exists with different bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OverwriteMode {
    /// Refuse and report a conflict.
    #[default]
    RefuseDifferent,
    /// Replace the old file, restoring it if the new one fails verification.
    ReplaceDifferent,
}

/// How one artifact should be placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterializeOptions {
    /// Link or copy policy.
    pub policy: LinkPolicy,
    /// Overwrite behaviour.
    pub overwrite: OverwriteMode,
}

impl Default for MaterializeOptions {
    fn default() -> Self {
        Self {
            policy: LinkPolicy::Auto,
            overwrite: OverwriteMode::RefuseDifferent,
        }
    }
}

/// What materialization actually did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializeOutcome {
    /// Final path inside the instance.
    pub path: PathBuf,
    /// How the bytes were placed; `None` when the target already matched.
    pub method: Option<LinkMethod>,
    /// Whether an existing different file was replaced.
    pub replaced: bool,
    /// Whether the target already had the expected bytes.
    pub already_present: bool,
}

/// Place one verified CAS object under `instance_root/relative`.
pub async fn materialize(
    cas: &CasStore,
    hash: &ContentHash,
    instance_root: impl AsRef<Path>,
    relative: impl AsRef<Path>,
    options: MaterializeOptions,
) -> Result<MaterializeOutcome, StorageError> {
    let instance_root = instance_root.as_ref().to_path_buf();
    let relative = relative.as_ref().to_path_buf();
    let source = cas.path_for(hash).await?;
    if !cas.verify(hash).await? {
        return Err(StorageError::Corrupt {
            path: source,
            reason: "stored object failed verification before materialization".to_owned(),
        });
    }

    if instance_root.as_os_str().is_empty() || !instance_root.is_absolute() {
        return Err(StorageError::InvalidRoot {
            root: instance_root.display().to_string(),
            reason: "instance root must be absolute".to_owned(),
        });
    }
    std::fs::create_dir_all(&instance_root)
        .map_err(|error| StorageError::io(&instance_root, error))?;
    let target = canonicalize_within(&instance_root, &relative)?;

    let hash = hash.clone();
    tokio::task::spawn_blocking(move || place(&source, &hash, &target, options))
        .await
        .map_err(join_error)?
}

fn place(
    source: &Path,
    hash: &ContentHash,
    target: &Path,
    options: MaterializeOptions,
) -> Result<MaterializeOutcome, StorageError> {
    let mut replaced = false;
    let mut already_present = false;

    match std::fs::symlink_metadata(target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(StorageError::Conflict {
                    path: target.to_path_buf(),
                    reason: "refusing to write through a symlink".to_owned(),
                });
            }
            if !metadata.is_file() {
                return Err(StorageError::Conflict {
                    path: target.to_path_buf(),
                    reason: "target exists and is not a regular file".to_owned(),
                });
            }
            if verify_file(target, hash).map_err(StorageError::from)? {
                already_present = true;
            } else {
                match options.overwrite {
                    OverwriteMode::RefuseDifferent => {
                        return Err(StorageError::Conflict {
                            path: target.to_path_buf(),
                            reason: "target exists with different bytes".to_owned(),
                        });
                    }
                    OverwriteMode::ReplaceDifferent => replaced = true,
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(StorageError::io(target, error)),
    }

    if already_present {
        return Ok(MaterializeOutcome {
            path: target.to_path_buf(),
            method: None,
            replaced: false,
            already_present: true,
        });
    }

    let parent = target.parent().ok_or_else(|| StorageError::InvalidPath {
        path: target.display().to_string(),
        reason: "target has no parent directory".to_owned(),
    })?;
    std::fs::create_dir_all(parent).map_err(|error| StorageError::io(parent, error))?;

    let backup = if replaced {
        let backup = parent.join(unique_temp_name("materialize-backup"));
        std::fs::rename(target, &backup).map_err(|error| StorageError::io(target, error))?;
        Some(backup)
    } else {
        None
    };

    let method = match link_into(source, target, options.policy) {
        Ok(method) => method,
        Err(error) => {
            restore_backup(backup.as_deref(), target);
            return Err(error);
        }
    };

    match verify_file(target, hash) {
        Ok(true) => {}
        Ok(false) => {
            let _ = remove_file_retry(target);
            restore_backup(backup.as_deref(), target);
            return Err(StorageError::Corrupt {
                path: target.to_path_buf(),
                reason: "materialized file does not match its digest".to_owned(),
            });
        }
        Err(error) => {
            let _ = remove_file_retry(target);
            restore_backup(backup.as_deref(), target);
            return Err(StorageError::from(error));
        }
    }

    if let Some(backup) = backup {
        let _ = remove_file_retry(backup);
    }

    Ok(MaterializeOutcome {
        path: target.to_path_buf(),
        method: Some(method),
        replaced,
        already_present: false,
    })
}

fn restore_backup(backup: Option<&Path>, target: &Path) {
    if let Some(backup) = backup {
        let _ = remove_file_retry(target);
        let _ = std::fs::rename(backup, target);
    }
}

fn join_error(error: JoinError) -> StorageError {
    StorageError::Utils(UtilsError::Join(error.to_string()))
}

/// Convenience wrapper that copies instead of linking.
///
/// Useful for callers that want to guarantee the instance owns its own inode
/// without constructing options by hand.
pub async fn materialize_copy(
    cas: &CasStore,
    hash: &ContentHash,
    instance_root: impl AsRef<Path>,
    relative: impl AsRef<Path>,
    overwrite: OverwriteMode,
) -> Result<MaterializeOutcome, StorageError> {
    materialize(
        cas,
        hash,
        instance_root,
        relative,
        MaterializeOptions {
            policy: LinkPolicy::Copy,
            overwrite,
        },
    )
    .await
}

/// Copy a source file that is not in the CAS into an instance.
///
/// The target is still verified against `hash` after the copy and rolled back
/// on mismatch. Prefer [`materialize`] for content-store objects.
pub fn materialize_external(
    source: impl AsRef<Path>,
    hash: &ContentHash,
    instance_root: impl AsRef<Path>,
    relative: impl AsRef<Path>,
    options: MaterializeOptions,
) -> Result<MaterializeOutcome, StorageError> {
    let source = source.as_ref();
    let instance_root = instance_root.as_ref();
    if !instance_root.is_absolute() {
        return Err(StorageError::InvalidRoot {
            root: instance_root.display().to_string(),
            reason: "instance root must be absolute".to_owned(),
        });
    }
    std::fs::create_dir_all(instance_root)
        .map_err(|error| StorageError::io(instance_root, error))?;
    let target = canonicalize_within(instance_root, relative)?;
    place(source, hash, &target, options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_db::Database;
    use launcher_db::StorageCategory;
    use launcher_utils::HashAlgorithm;

    const BYTES: &[u8] = b"managed artifact bytes";

    fn hash(bytes: &[u8]) -> ContentHash {
        let hex = launcher_utils::hash_reader(HashAlgorithm::Sha256, bytes).expect("hash");
        ContentHash::new(HashAlgorithm::Sha256, hex).expect("content hash")
    }

    async fn cas(dir: &Path) -> CasStore {
        let root = crate::roots::StorageRoot::new(
            "objects",
            "Objects",
            dir.join("objects"),
            StorageCategory::Objects,
            0,
        )
        .expect("root");
        let config = crate::roots::StorageConfig::new(vec![root]).expect("config");
        let cas = CasStore::new(config, Database::open_in_memory().expect("db")).expect("cas");
        cas.put_reader(Some(&hash(BYTES)), BYTES)
            .await
            .expect("put");
        cas
    }

    #[tokio::test]
    async fn refuses_to_overwrite_a_different_file_by_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = cas(dir.path()).await;
        let instance = dir.path().join("instance");
        let target = instance.join("mods/artifact.jar");
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(&target, b"user file").expect("write");

        let error = materialize(
            &cas,
            &hash(BYTES),
            &instance,
            "mods/artifact.jar",
            MaterializeOptions::default(),
        )
        .await
        .expect_err("conflict");
        assert!(matches!(error, StorageError::Conflict { .. }));
        assert_eq!(std::fs::read(&target).expect("read"), b"user file");
    }

    #[tokio::test]
    async fn explicit_overwrite_replaces_and_verifies() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = cas(dir.path()).await;
        let instance = dir.path().join("instance");
        let target = instance.join("mods/artifact.jar");
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(&target, b"old bytes").expect("write");

        let outcome = materialize(
            &cas,
            &hash(BYTES),
            &instance,
            "mods/artifact.jar",
            MaterializeOptions {
                policy: LinkPolicy::Copy,
                overwrite: OverwriteMode::ReplaceDifferent,
            },
        )
        .await
        .expect("materialize");
        assert!(outcome.replaced);
        assert!(!outcome.already_present);
        assert!(matches!(outcome.method, Some(LinkMethod::Copy)));
        assert_eq!(std::fs::read(&target).expect("read"), BYTES);
        // the rollback backup must not linger
        let leftovers: Vec<_> = std::fs::read_dir(target.parent().expect("parent"))
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name())
            .filter(|name| name.to_string_lossy().contains("materialize-backup"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn matching_target_is_already_present() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = cas(dir.path()).await;
        let instance = dir.path().join("instance");
        let target = instance.join("mods/artifact.jar");
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(&target, BYTES).expect("write");

        let outcome = materialize_copy(
            &cas,
            &hash(BYTES),
            &instance,
            "mods/artifact.jar",
            OverwriteMode::RefuseDifferent,
        )
        .await
        .expect("materialize");
        assert!(outcome.already_present);
        assert!(!outcome.replaced);
        assert!(outcome.method.is_none());
    }

    #[tokio::test]
    async fn traversal_outside_the_instance_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = cas(dir.path()).await;
        let instance = dir.path().join("instance");
        std::fs::create_dir_all(&instance).expect("mkdir");

        let error = materialize(
            &cas,
            &hash(BYTES),
            &instance,
            "../escape.jar",
            MaterializeOptions::default(),
        )
        .await
        .expect_err("traversal");
        assert!(matches!(
            error,
            StorageError::InvalidPath { .. } | StorageError::Utils(_)
        ));
        assert!(!dir.path().join("escape.jar").exists());
    }

    #[test]
    fn external_copy_materializes_and_checks_the_digest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source.jar");
        std::fs::write(&source, BYTES).expect("write source");
        let instance = dir.path().join("instance");
        let outcome = materialize_external(
            &source,
            &hash(BYTES),
            &instance,
            "mods/artifact.jar",
            MaterializeOptions::default(),
        )
        .expect("materialize");
        assert!(outcome.method.is_some());
        assert_eq!(
            std::fs::read(instance.join("mods/artifact.jar")).expect("read"),
            BYTES
        );

        std::fs::write(&source, b"wrong").expect("write wrong");
        let error = materialize_external(
            &source,
            &hash(BYTES),
            &instance,
            "mods/other.jar",
            MaterializeOptions::default(),
        )
        .expect_err("mismatch");
        assert!(matches!(error, StorageError::Corrupt { .. }));
        assert!(!instance.join("mods/other.jar").exists());
    }

    #[test]
    fn copy_helper_is_reachable_without_async() {
        // keep the helper imported and check its error path on a relative root
        let dir = tempfile::tempdir().expect("tempdir");
        let error = materialize_external(
            dir.path().join("missing"),
            &hash(BYTES),
            "relative",
            "mods/x.jar",
            MaterializeOptions::default(),
        )
        .expect_err("relative root");
        assert!(matches!(error, StorageError::InvalidRoot { .. }));
    }

    #[test]
    fn failed_replace_restores_the_original_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("instance/mods/artifact.jar");
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(&target, b"old bytes").expect("write");

        let error = place(
            &dir.path().join("missing-source.jar"),
            &hash(BYTES),
            &target,
            MaterializeOptions {
                policy: LinkPolicy::Copy,
                overwrite: OverwriteMode::ReplaceDifferent,
            },
        )
        .expect_err("missing source");
        assert!(matches!(error, StorageError::Io { .. }));
        assert_eq!(std::fs::read(&target).expect("read"), b"old bytes");
        let leftovers: Vec<_> = std::fs::read_dir(target.parent().expect("parent"))
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name())
            .filter(|name| name.to_string_lossy().contains("materialize-backup"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[tokio::test]
    async fn unverified_stored_object_is_not_materialized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cas = cas(dir.path()).await;
        let instance = dir.path().join("instance");
        std::fs::create_dir_all(&instance).expect("mkdir");

        // remove the stored bytes; the CAS row still exists but the file is gone
        let path = cas.path_for(&hash(BYTES)).await.expect("path");
        std::fs::remove_file(path).expect("remove object");
        let error = materialize(
            &cas,
            &hash(BYTES),
            &instance,
            "mods/artifact.jar",
            MaterializeOptions::default(),
        )
        .await
        .expect_err("missing object");
        assert!(matches!(error, StorageError::ArtifactNotFound { .. }));
    }
}
