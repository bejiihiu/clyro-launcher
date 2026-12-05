//! Ingesting provider-local files into the content-addressed store.
//!
//! Git and artifact-store providers materialize bytes themselves and return a
//! machine-local path instead of a URL. The pack installer never materializes
//! from that path directly: the bytes are verified, hashed and copied into the
//! shared CAS first, so the instance links to immutable content and later
//! repair/upgrade runs do not depend on a cache directory that may be gone.

use std::path::Path;

use launcher_storage::CasStore;
use launcher_utils::{ContentHash, HashAlgorithm, hash_file};
use pack_core::ArtifactHashes;

use crate::error::PackInstallError;

/// Verify a local provider file and ingest it into the CAS.
///
/// `expected_sha256` is normally the provider or lock digest. When it is absent
/// (a draft from a local provider that only reported SHA-1/SHA-512) the digest is
/// computed here. Every other hash present in `hashes` is verified against the
/// bytes as a cross-check, and a declared size must match the file.
///
/// Returns the lowercase SHA-256 hex digest of the stored object.
pub async fn ingest_local(
    cas: &CasStore,
    source: &Path,
    expected_sha256: Option<&str>,
    hashes: &ArtifactHashes,
    expected_size: u64,
) -> Result<String, PackInstallError> {
    let metadata = tokio::fs::symlink_metadata(source)
        .await
        .map_err(|error| PackInstallError::io(source, error))?;
    if metadata.file_type().is_symlink() {
        return Err(PackInstallError::InvalidTarget {
            target: source.display().to_string(),
            detail: "provider local file is a symlink".to_owned(),
        });
    }
    if !metadata.is_file() {
        return Err(PackInstallError::InvalidTarget {
            target: source.display().to_string(),
            detail: "provider local path is not a regular file".to_owned(),
        });
    }
    if expected_size > 0 && metadata.len() != expected_size {
        return Err(PackInstallError::MetadataMismatch {
            artifact: source.display().to_string(),
            detail: format!(
                "local file size {} differs from the declared {}",
                metadata.len(),
                expected_size
            ),
        });
    }

    let path = source.to_path_buf();
    let sha256 = tokio::task::spawn_blocking(move || hash_file(HashAlgorithm::Sha256, &path))
        .await
        .map_err(|error| PackInstallError::Options(format!("hashing task failed: {error}")))??;

    if let Some(expected) = expected_sha256
        && !expected.eq_ignore_ascii_case(&sha256)
    {
        return Err(PackInstallError::MetadataMismatch {
            artifact: source.display().to_string(),
            detail: "computed SHA-256 differs from the provider digest".to_owned(),
        });
    }

    verify_extra_hash(source, hashes.sha1.as_deref(), HashAlgorithm::Sha1).await?;
    verify_extra_hash(source, hashes.sha512.as_deref(), HashAlgorithm::Sha512).await?;

    let content = ContentHash::new(HashAlgorithm::Sha256, &sha256)?;
    cas.put_file(source, Some(&content)).await?;
    Ok(sha256)
}

async fn verify_extra_hash(
    source: &Path,
    expected: Option<&str>,
    algorithm: HashAlgorithm,
) -> Result<(), PackInstallError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let path = source.to_path_buf();
    let actual = tokio::task::spawn_blocking(move || hash_file(algorithm, &path))
        .await
        .map_err(|error| PackInstallError::Options(format!("hashing task failed: {error}")))??;
    let expected = ContentHash::new(algorithm, expected)?;
    if actual != expected.hex {
        return Err(PackInstallError::MetadataMismatch {
            artifact: source.display().to_string(),
            detail: format!("{} hash differs from the declared digest", algorithm),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use launcher_db::Database;
    use launcher_storage::{StorageConfig, StorageRoot};
    use tempfile::TempDir;

    use super::*;

    async fn cas(root: &TempDir) -> CasStore {
        let database = Database::open(root.path().join("db.sqlite")).expect("db");
        let objects = root.path().join("objects");
        let config = StorageConfig::new(vec![
            StorageRoot::new(
                "objects",
                "objects",
                objects,
                launcher_db::StorageCategory::Objects,
                0,
            )
            .expect("root"),
        ])
        .expect("config");
        CasStore::new(config, database).expect("cas")
    }

    #[tokio::test]
    async fn verifies_and_ingests_a_local_file() {
        let temp = TempDir::new().expect("temp");
        let cas = cas(&temp).await;
        let source = temp.path().join("thing.bin");
        tokio::fs::write(&source, b"hello").await.expect("write");
        let sha256 = hash_file(HashAlgorithm::Sha256, &source).expect("hash");
        let sha1 = hash_file(HashAlgorithm::Sha1, &source).expect("hash");
        let hashes = ArtifactHashes {
            sha256: Some(sha256.clone()),
            sha1: Some(sha1),
            ..ArtifactHashes::default()
        };
        let stored = ingest_local(&cas, &source, Some(&sha256), &hashes, 5)
            .await
            .expect("ingest");
        assert_eq!(stored, sha256);
        let content = ContentHash::new(HashAlgorithm::Sha256, &sha256).expect("hash");
        assert!(cas.contains(&content).await.expect("contains"));
    }

    #[tokio::test]
    async fn rejects_a_digest_mismatch() {
        let temp = TempDir::new().expect("temp");
        let cas = cas(&temp).await;
        let source = temp.path().join("thing.bin");
        tokio::fs::write(&source, b"hello").await.expect("write");
        let error = ingest_local(
            &cas,
            &source,
            Some(&"a".repeat(64)),
            &ArtifactHashes::from_sha256("a".repeat(64)),
            5,
        )
        .await
        .expect_err("mismatch");
        assert!(matches!(error, PackInstallError::MetadataMismatch { .. }));
    }
}
