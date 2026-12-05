//! Local-directory store.
//!
//! The object key is joined with the shared path gate, symlinks are resolved
//! against the root, and only regular files are accepted. The file is hashed
//! once at resolution time; nothing is copied or moved.

use std::path::{Path, PathBuf};

use launcher_utils::{HashAlgorithm, hash_file, safe_join};

use crate::error::ArtifactStoreError;
use crate::object::validate_object_key;

/// What a local lookup learned.
pub(crate) struct LocalObject {
    /// Canonical file path inside the store root.
    pub path: PathBuf,
    /// Exact file size.
    pub size: u64,
    /// SHA-256 of the file.
    pub sha256: String,
}

/// Verifies that `object` exists under `root` and hashes it.
pub(crate) async fn resolve(
    store: &str,
    root: &Path,
    object: &str,
) -> Result<LocalObject, ArtifactStoreError> {
    validate_object_key(object)?;

    let joined = safe_join(root, object).map_err(|error| ArtifactStoreError::InvalidObject {
        object: object.to_owned(),
        reason: error.to_string(),
    })?;

    let store_name = store.to_owned();
    let object_name = object.to_owned();
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let canonical = launcher_utils::canonicalize_within(&root, &joined).map_err(|error| {
            ArtifactStoreError::Denied {
                store: store_name.clone(),
                object: object_name.clone(),
                reason: format!("path escapes the store root: {error}"),
            }
        })?;

        let metadata = std::fs::metadata(&canonical).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ArtifactStoreError::NotFound {
                    store: store_name.clone(),
                    object: object_name.clone(),
                }
            } else {
                ArtifactStoreError::Io {
                    store: store_name.clone(),
                    path: canonical.clone(),
                    source: error,
                }
            }
        })?;
        if !metadata.is_file() {
            return Err(ArtifactStoreError::NotFound {
                store: store_name.clone(),
                object: object_name.clone(),
            });
        }
        if metadata.len() > pack_core::model::hashes::MAX_ARTIFACT_SIZE {
            return Err(ArtifactStoreError::InvalidObject {
                object: object_name.clone(),
                reason: format!(
                    "file is {} bytes, above the {} byte artifact limit",
                    metadata.len(),
                    pack_core::model::hashes::MAX_ARTIFACT_SIZE
                ),
            });
        }

        let sha256 = hash_file(HashAlgorithm::Sha256, &canonical).map_err(|error| {
            ArtifactStoreError::Io {
                store: store_name.clone(),
                path: canonical.clone(),
                source: std::io::Error::other(error.to_string()),
            }
        })?;

        Ok(LocalObject {
            path: canonical,
            size: metadata.len(),
            sha256,
        })
    })
    .await
    .map_err(|error| ArtifactStoreError::Network {
        store: store.to_owned(),
        message: format!("local hashing task failed: {error}"),
    })?
}
