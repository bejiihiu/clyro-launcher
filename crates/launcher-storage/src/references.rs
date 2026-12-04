//! Artifact registration and reference accounting.
//!
//! The CAS owns bytes; this module owns the database side. Every artifact gets
//! one row keyed by `(algorithm, hash)`, every successful check gets a
//! verification row, and every owner that needs the bytes adds a reference.
//! References are what keep the garbage collector from deleting shared files;
//! this module only reports orphan candidates, it never deletes them.

use std::collections::BTreeSet;

use launcher_core::{InstanceId, OWNER_TYPE_INSTANCE};
use launcher_db::{
    ArtifactRecord, ArtifactReferenceRecord, ArtifactVerificationRecord, Database,
    VerificationStatus,
};
use launcher_utils::{ContentHash, HashAlgorithm, Timestamp, now_unix};
use uuid::Uuid;

use crate::error::StorageError;

/// Longest owner type or purpose token we accept.
pub const MAX_REFERENCE_TOKEN_LEN: usize = 128;

/// Longest owner id we accept.
pub const MAX_OWNER_ID_LEN: usize = 256;

/// Who holds an artifact reference.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReferenceOwner {
    /// Namespace, e.g. `instance`, `installation`, `pack_install`.
    pub owner_type: String,
    /// Id inside that namespace.
    pub owner_id: String,
}

impl ReferenceOwner {
    /// Build a validated owner.
    pub fn new(
        owner_type: impl Into<String>,
        owner_id: impl Into<String>,
    ) -> Result<Self, StorageError> {
        let owner = Self {
            owner_type: owner_type.into(),
            owner_id: owner_id.into(),
        };
        owner.validate()?;
        Ok(owner)
    }

    /// Owner for an instance.
    pub fn instance(id: &InstanceId) -> Self {
        Self {
            owner_type: OWNER_TYPE_INSTANCE.to_owned(),
            owner_id: id.as_str().to_owned(),
        }
    }

    /// Reject empty or control-character values.
    pub fn validate(&self) -> Result<(), StorageError> {
        validate_token("owner type", &self.owner_type, MAX_REFERENCE_TOKEN_LEN)?;
        validate_token("owner id", &self.owner_id, MAX_OWNER_ID_LEN)
    }
}

/// Reference and verification operations over `launcher-db`.
#[derive(Debug, Clone)]
pub struct ReferenceManager {
    database: Database,
}

impl ReferenceManager {
    /// Wrap a database handle.
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    /// The underlying database handle.
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Insert or refresh an artifact row and return its stored id.
    ///
    /// The unique `(hash_algorithm, hash)` constraint makes this the
    /// collapse point for two downloads of the same bytes.
    pub async fn register_artifact(&self, record: &ArtifactRecord) -> Result<String, StorageError> {
        validate_artifact_record(record)?;
        let mut record = record.clone();
        if record.id.is_empty() {
            record.id = Uuid::new_v4().to_string();
        }
        self.database
            .artifacts()
            .upsert(&record)
            .await
            .map_err(Into::into)
    }

    /// Record one verification result.
    pub async fn record_verification(
        &self,
        record: &ArtifactVerificationRecord,
    ) -> Result<(), StorageError> {
        if record.artifact_id.is_empty() {
            return Err(StorageError::InvalidReference {
                reason: "verification is missing an artifact id".to_owned(),
            });
        }
        ContentHash::new(
            record.algorithm.parse::<HashAlgorithm>().map_err(|error| {
                StorageError::InvalidReference {
                    reason: error.to_string(),
                }
            })?,
            &record.expected_hash,
        )
        .map_err(|error| StorageError::InvalidReference {
            reason: error.to_string(),
        })?;
        if record.checked_at < 0 {
            return Err(StorageError::InvalidReference {
                reason: "verification timestamp is negative".to_owned(),
            });
        }
        self.database
            .artifact_verifications()
            .record(record)
            .await
            .map_err(Into::into)
    }

    /// Record a successful check for an artifact.
    pub async fn record_verified(
        &self,
        artifact_id: &str,
        hash: &ContentHash,
        actual_hash: &str,
    ) -> Result<(), StorageError> {
        let record = ArtifactVerificationRecord {
            id: Uuid::new_v4().to_string(),
            artifact_id: artifact_id.to_owned(),
            algorithm: hash.algorithm.as_str().to_owned(),
            expected_hash: hash.hex.clone(),
            actual_hash: Some(actual_hash.to_owned()),
            size_ok: true,
            status: VerificationStatus::Verified,
            checked_at: now_unix(),
            error: None,
        };
        self.record_verification(&record).await
    }

    /// Add one reference, returning the stored id.
    ///
    /// Adding the same tuple twice is a no-op and returns the existing id.
    pub async fn add_reference(
        &self,
        artifact_id: &str,
        owner: &ReferenceOwner,
        purpose: &str,
    ) -> Result<String, StorageError> {
        let mut ids = self.add_references(artifact_id, owner, &[purpose]).await?;
        ids.pop().ok_or_else(|| StorageError::InvalidReference {
            reason: "reference was not stored".to_owned(),
        })
    }

    /// Add several references to one artifact in a single transaction.
    ///
    /// Duplicate purposes in `purposes` collapse; re-adding an existing tuple
    /// leaves the row untouched. The artifact must already be registered.
    pub async fn add_references(
        &self,
        artifact_id: &str,
        owner: &ReferenceOwner,
        purposes: &[&str],
    ) -> Result<Vec<String>, StorageError> {
        if artifact_id.is_empty() {
            return Err(StorageError::InvalidReference {
                reason: "artifact id is empty".to_owned(),
            });
        }
        owner.validate()?;

        let unique: BTreeSet<String> = purposes
            .iter()
            .map(|purpose| {
                validate_token("purpose", purpose, MAX_REFERENCE_TOKEN_LEN)?;
                Ok((*purpose).to_owned())
            })
            .collect::<Result<_, StorageError>>()?;
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        if self.database.artifacts().get(artifact_id).await?.is_none() {
            return Err(StorageError::ArtifactNotRegistered {
                id: artifact_id.to_owned(),
            });
        }

        let owner = owner.clone();
        let artifact_id = artifact_id.to_owned();
        let purposes: Vec<String> = unique.into_iter().collect();
        let candidates: Vec<(String, String)> = purposes
            .iter()
            .map(|purpose| (Uuid::new_v4().to_string(), purpose.clone()))
            .collect();
        let created_at = now_unix();

        self.database
            .transaction(move |tx| {
                let mut stored = Vec::with_capacity(candidates.len());
                for (id, purpose) in &candidates {
                    tx.execute(
                        "INSERT INTO artifact_references (id, artifact_id, owner_type, owner_id, purpose, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT (artifact_id, owner_type, owner_id, purpose) DO NOTHING",
                        (
                            id,
                            &artifact_id,
                            &owner.owner_type,
                            &owner.owner_id,
                            purpose,
                            created_at,
                        ),
                    )?;
                    let stored_id: String = tx.query_row(
                        "SELECT id FROM artifact_references WHERE artifact_id = ?1 AND owner_type = ?2 AND owner_id = ?3 AND purpose = ?4",
                        (&artifact_id, &owner.owner_type, &owner.owner_id, purpose),
                        |row| row.get(0),
                    )?;
                    stored.push(stored_id);
                }
                Ok(stored)
            })
            .await
            .map_err(Into::into)
    }

    /// Remove one reference tuple.
    pub async fn remove_reference(
        &self,
        artifact_id: &str,
        owner: &ReferenceOwner,
        purpose: &str,
    ) -> Result<bool, StorageError> {
        owner.validate()?;
        validate_token("purpose", purpose, MAX_REFERENCE_TOKEN_LEN)?;
        self.database
            .artifact_references()
            .remove(artifact_id, &owner.owner_type, &owner.owner_id, purpose)
            .await
            .map_err(Into::into)
    }

    /// Remove every reference held by one owner.
    pub async fn remove_owner(&self, owner: &ReferenceOwner) -> Result<usize, StorageError> {
        owner.validate()?;
        self.database
            .artifact_references()
            .remove_owner(&owner.owner_type, &owner.owner_id)
            .await
            .map_err(Into::into)
    }

    /// References pointing at one artifact.
    pub async fn list_for_artifact(
        &self,
        artifact_id: &str,
    ) -> Result<Vec<ArtifactReferenceRecord>, StorageError> {
        self.database
            .artifact_references()
            .list_for_artifact(artifact_id)
            .await
            .map_err(Into::into)
    }

    /// References held by one owner.
    pub async fn list_for_owner(
        &self,
        owner: &ReferenceOwner,
    ) -> Result<Vec<ArtifactReferenceRecord>, StorageError> {
        owner.validate()?;
        self.database
            .artifact_references()
            .list_for_owner(&owner.owner_type, &owner.owner_id)
            .await
            .map_err(Into::into)
    }

    /// Number of references pointing at an artifact.
    pub async fn reference_count(&self, artifact_id: &str) -> Result<i64, StorageError> {
        self.database
            .artifact_references()
            .count_for_artifact(artifact_id)
            .await
            .map_err(Into::into)
    }

    /// Artifacts with no owner created at or before `before`.
    ///
    /// This is a read-only candidate list; the GC planner adds the grace period
    /// and performs the actual deletion.
    pub async fn orphan_candidates(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<ArtifactRecord>, StorageError> {
        let limit = i64::from(limit);
        self.database
            .artifacts()
            .list_unreferenced(before.as_unix(), limit)
            .await
            .map_err(Into::into)
    }
}

fn validate_artifact_record(record: &ArtifactRecord) -> Result<(), StorageError> {
    if record.hash.is_empty() {
        return Err(StorageError::InvalidReference {
            reason: "artifact hash is empty".to_owned(),
        });
    }
    let algorithm = record
        .hash_algorithm
        .parse::<HashAlgorithm>()
        .map_err(|error| StorageError::InvalidReference {
            reason: error.to_string(),
        })?;
    ContentHash::new(algorithm, &record.hash).map_err(|error| StorageError::InvalidReference {
        reason: error.to_string(),
    })?;
    if record.size < 0 {
        return Err(StorageError::InvalidReference {
            reason: "artifact size is negative".to_owned(),
        });
    }
    if record.storage_path.is_empty() {
        return Err(StorageError::InvalidReference {
            reason: "artifact storage path is empty".to_owned(),
        });
    }
    Ok(())
}

fn validate_token(label: &str, value: &str, max_len: usize) -> Result<(), StorageError> {
    if value.is_empty() {
        return Err(StorageError::InvalidReference {
            reason: format!("{label} is empty"),
        });
    }
    if value.len() > max_len {
        return Err(StorageError::InvalidReference {
            reason: format!("{label} is longer than {max_len} bytes"),
        });
    }
    if value.chars().any(char::is_control) {
        return Err(StorageError::InvalidReference {
            reason: format!("{label} contains control characters"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_db::Database;
    use launcher_utils::HashAlgorithm;

    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    async fn manager() -> ReferenceManager {
        let database = Database::open_in_memory().expect("db");
        ReferenceManager::new(database)
    }

    fn record() -> ArtifactRecord {
        ArtifactRecord {
            id: "artifact-1".to_owned(),
            hash_algorithm: "sha256".to_owned(),
            hash: SHA256_ABC.to_owned(),
            size: 3,
            storage_root_id: None,
            storage_path: "sha256/ba/7816".to_owned(),
            verification_status: VerificationStatus::Verified,
            verified_at: Some(now_unix()),
            created_at: now_unix(),
            last_accessed_at: None,
        }
    }

    #[tokio::test]
    async fn references_are_idempotent_and_counted() {
        let manager = manager().await;
        let id = manager
            .register_artifact(&record())
            .await
            .expect("register");
        let owner = ReferenceOwner::new("instance", "survival").expect("owner");

        let first = manager
            .add_reference(&id, &owner, "library")
            .await
            .expect("add");
        let second = manager
            .add_reference(&id, &owner, "library")
            .await
            .expect("add again");
        assert_eq!(first, second);
        assert_eq!(manager.reference_count(&id).await.expect("count"), 1);

        let other = ReferenceOwner::new("instance", "fabric-test").expect("owner");
        manager
            .add_reference(&id, &other, "library")
            .await
            .expect("add other");
        assert_eq!(manager.reference_count(&id).await.expect("count"), 2);
    }

    #[tokio::test]
    async fn multi_reference_add_is_one_transaction_and_dedupes() {
        let manager = manager().await;
        let id = manager
            .register_artifact(&record())
            .await
            .expect("register");
        let owner = ReferenceOwner::new("installation", "install-1").expect("owner");

        let ids = manager
            .add_references(&id, &owner, &["library", "library", "client"])
            .await
            .expect("add many");
        assert_eq!(ids.len(), 2);
        assert_eq!(manager.reference_count(&id).await.expect("count"), 2);

        let listed = manager.list_for_owner(&owner).await.expect("list");
        assert_eq!(listed.len(), 2);
    }

    #[tokio::test]
    async fn orphan_candidates_appear_only_after_the_last_reference_goes() {
        let manager = manager().await;
        let id = manager
            .register_artifact(&record())
            .await
            .expect("register");
        let owner = ReferenceOwner::new("instance", "survival").expect("owner");
        manager
            .add_reference(&id, &owner, "library")
            .await
            .expect("add");

        let before = Timestamp::from_unix(now_unix() + 1);
        assert!(
            manager
                .orphan_candidates(before, 10)
                .await
                .expect("orphans")
                .is_empty()
        );

        manager.remove_owner(&owner).await.expect("remove owner");
        let orphans = manager
            .orphan_candidates(before, 10)
            .await
            .expect("orphans");
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].id, id);
    }

    #[tokio::test]
    async fn unknown_artifacts_and_bad_tokens_are_rejected() {
        let manager = manager().await;
        let owner = ReferenceOwner::new("instance", "survival").expect("owner");

        let error = manager
            .add_reference("missing", &owner, "library")
            .await
            .expect_err("unknown artifact");
        assert!(matches!(error, StorageError::ArtifactNotRegistered { .. }));

        assert!(ReferenceOwner::new("", "id").is_err());
        assert!(ReferenceOwner::new("instance", "id\n").is_err());
        let id = manager
            .register_artifact(&record())
            .await
            .expect("register");
        let error = manager
            .add_reference(&id, &owner, "")
            .await
            .expect_err("empty purpose");
        assert!(matches!(error, StorageError::InvalidReference { .. }));
    }

    #[tokio::test]
    async fn verification_rows_update_the_artifact_status() {
        let manager = manager().await;
        let id = manager
            .register_artifact(&record())
            .await
            .expect("register");
        let hash = ContentHash::new(HashAlgorithm::Sha256, SHA256_ABC).expect("hash");

        manager
            .record_verified(&id, &hash, SHA256_ABC)
            .await
            .expect("verify");
        let stored = manager
            .database()
            .artifacts()
            .get(&id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(stored.verification_status, VerificationStatus::Verified);
        assert_eq!(
            manager
                .database()
                .artifact_verifications()
                .list_for_artifact(&id, 10)
                .await
                .expect("history")
                .len(),
            1
        );
    }
}
