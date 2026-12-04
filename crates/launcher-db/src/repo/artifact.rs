//! Repositories for content-addressed storage: artifacts, references, verifications and roots.

use launcher_utils::now_unix;
use rusqlite::{Row, params};

use crate::Database;
use crate::DbError;
use crate::model::{
    ArtifactRecord, ArtifactReferenceRecord, ArtifactVerificationRecord, StorageCategory,
    StorageMigrationRecord, StorageRootRecord, VerificationStatus,
};
use crate::repo::{query_all, query_optional, row};

impl Database {
    /// Repository for artifacts.
    pub fn artifacts(&self) -> Artifacts<'_> {
        Artifacts::new(self)
    }

    /// Repository for artifact references.
    pub fn artifact_references(&self) -> ArtifactReferences<'_> {
        ArtifactReferences::new(self)
    }

    /// Repository for the artifact verification history.
    pub fn artifact_verifications(&self) -> ArtifactVerifications<'_> {
        ArtifactVerifications::new(self)
    }

    /// Repository for storage roots.
    pub fn storage_roots(&self) -> StorageRoots<'_> {
        StorageRoots::new(self)
    }

    /// Repository for root-to-root relocation jobs.
    pub fn storage_migrations(&self) -> StorageMigrations<'_> {
        StorageMigrations::new(self)
    }
}

const SELECT_ARTIFACT_BY_ID: &str = "SELECT id, hash_algorithm, hash, size, storage_root_id, storage_path, verification_status, verified_at, created_at, last_accessed_at FROM artifacts WHERE id = ?1";

const SELECT_ARTIFACT_BY_HASH: &str = "SELECT id, hash_algorithm, hash, size, storage_root_id, storage_path, verification_status, verified_at, created_at, last_accessed_at FROM artifacts WHERE hash_algorithm = ?1 AND hash = ?2 ORDER BY created_at LIMIT 1";

const SELECT_ALL_ARTIFACTS: &str = "SELECT id, hash_algorithm, hash, size, storage_root_id, storage_path, verification_status, verified_at, created_at, last_accessed_at FROM artifacts ORDER BY created_at, id";

/// CRUD and retention queries for `artifacts`.
pub struct Artifacts<'a> {
    db: &'a Database,
}

impl<'a> Artifacts<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a new artifact row. Returns a unique violation if `(algorithm, hash)` exists.
    pub async fn insert(&self, record: &ArtifactRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO artifacts (id, hash_algorithm, hash, size, storage_root_id, storage_path, verification_status, verified_at, created_at, last_accessed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        record.id,
                        record.hash_algorithm,
                        record.hash,
                        record.size,
                        record.storage_root_id,
                        record.storage_path,
                        record.verification_status.as_str(),
                        record.verified_at,
                        record.created_at,
                        record.last_accessed_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts by `(algorithm, hash)` or updates the mutable columns. Returns the stored id.
    ///
    /// This is the registration path: two downloads of the same bytes must collapse into one
    /// row even when they raced.
    pub async fn upsert(&self, record: &ArtifactRecord) -> Result<String, DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                let id = conn.query_row(
                    "INSERT INTO artifacts (id, hash_algorithm, hash, size, storage_root_id, storage_path, verification_status, verified_at, created_at, last_accessed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT (hash_algorithm, hash) DO UPDATE SET
                        size = excluded.size,
                        storage_root_id = excluded.storage_root_id,
                        storage_path = excluded.storage_path,
                        verification_status = excluded.verification_status,
                        verified_at = excluded.verified_at,
                        last_accessed_at = excluded.last_accessed_at
                     RETURNING id",
                    params![
                        record.id,
                        record.hash_algorithm,
                        record.hash,
                        record.size,
                        record.storage_root_id,
                        record.storage_path,
                        record.verification_status.as_str(),
                        record.verified_at,
                        record.created_at,
                        record.last_accessed_at,
                    ],
                    |row| row.get::<_, String>(0),
                )?;
                Ok(id)
            })
            .await
    }

    /// Fetches one artifact by id.
    pub async fn get(&self, id: &str) -> Result<Option<ArtifactRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(conn, SELECT_ARTIFACT_BY_ID, params![id], map_artifact)
            })
            .await
    }

    /// Finds an artifact by content identity.
    pub async fn get_by_hash(
        &self,
        algorithm: &str,
        hash: &str,
    ) -> Result<Option<ArtifactRecord>, DbError> {
        let algorithm = algorithm.to_owned();
        let hash = hash.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    SELECT_ARTIFACT_BY_HASH,
                    params![algorithm, hash],
                    map_artifact,
                )
            })
            .await
    }

    /// Lists every artifact, oldest first.
    pub async fn list(&self) -> Result<Vec<ArtifactRecord>, DbError> {
        self.db
            .call(|conn| query_all(conn, SELECT_ALL_ARTIFACTS, params![], map_artifact))
            .await
    }

    /// Lists artifacts that live under one root.
    pub async fn list_by_root(&self, root_id: &str) -> Result<Vec<ArtifactRecord>, DbError> {
        let root_id = root_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, hash_algorithm, hash, size, storage_root_id, storage_path, verification_status, verified_at, created_at, last_accessed_at FROM artifacts WHERE storage_root_id = ?1 ORDER BY created_at",
                    params![root_id],
                    map_artifact,
                )
            })
            .await
    }

    /// Lists artifacts whose last successful verification is missing or older than `before`.
    pub async fn list_stale(
        &self,
        before: i64,
        limit: i64,
    ) -> Result<Vec<ArtifactRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, hash_algorithm, hash, size, storage_root_id, storage_path, verification_status, verified_at, created_at, last_accessed_at FROM artifacts WHERE verified_at IS NULL OR verified_at < ?1 ORDER BY COALESCE(verified_at, 0), created_at LIMIT ?2",
                    params![before, limit],
                    map_artifact,
                )
            })
            .await
    }

    /// Lists artifacts no owner references and that are older than `created_before`.
    ///
    /// The GC planner applies its own grace period on top; this is the raw candidate query.
    pub async fn list_unreferenced(
        &self,
        created_before: i64,
        limit: i64,
    ) -> Result<Vec<ArtifactRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT a.id, a.hash_algorithm, a.hash, a.size, a.storage_root_id, a.storage_path, a.verification_status, a.verified_at, a.created_at, a.last_accessed_at
                     FROM artifacts a
                     WHERE a.created_at <= ?1
                       AND NOT EXISTS (SELECT 1 FROM artifact_references r WHERE r.artifact_id = a.id)
                     ORDER BY a.created_at, a.id
                     LIMIT ?2",
                    params![created_before, limit],
                    map_artifact,
                )
            })
            .await
    }

    /// Updates the verification columns after a check.
    pub async fn set_verification(
        &self,
        id: &str,
        status: VerificationStatus,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE artifacts SET verification_status = ?2, verified_at = CASE WHEN ?2 = 'verified' THEN ?3 ELSE verified_at END WHERE id = ?1",
                    params![id, status.as_str(), now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Records a read/link so retention policies can see recent use.
    pub async fn touch(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE artifacts SET last_accessed_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes an artifact. References and verification rows cascade.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute("DELETE FROM artifacts WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// Number of registered artifacts.
    pub async fn count(&self) -> Result<i64, DbError> {
        self.db
            .call(
                |conn| Ok(conn.query_row("SELECT COUNT(*) FROM artifacts", [], |row| row.get(0))?),
            )
            .await
    }

    /// Sum of artifact sizes in bytes.
    pub async fn total_size(&self) -> Result<i64, DbError> {
        self.db
            .call(|conn| {
                Ok(
                    conn.query_row("SELECT COALESCE(SUM(size), 0) FROM artifacts", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .await
    }

    /// How many owners reference one artifact.
    pub async fn reference_count(&self, id: &str) -> Result<i64, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM artifact_references WHERE artifact_id = ?1",
                    params![id],
                    |row| row.get(0),
                )?)
            })
            .await
    }

    /// Reference counts for every referenced artifact, used by the GC report.
    pub async fn reference_counts(&self) -> Result<Vec<(String, i64)>, DbError> {
        self.db
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT artifact_id, COUNT(*) FROM artifact_references GROUP BY artifact_id ORDER BY artifact_id",
                )?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push((row::text(row, 0)?, row::int(row, 1)?));
                }
                Ok(out)
            })
            .await
    }
}

fn map_artifact(row: &Row<'_>) -> Result<ArtifactRecord, DbError> {
    Ok(ArtifactRecord {
        id: row::text(row, 0)?,
        hash_algorithm: row::text(row, 1)?,
        hash: row::text(row, 2)?,
        size: row::int(row, 3)?,
        storage_root_id: row::opt_text(row, 4)?,
        storage_path: row::text(row, 5)?,
        verification_status: row::value(row, 6)?,
        verified_at: row::opt_int(row, 7)?,
        created_at: row::int(row, 8)?,
        last_accessed_at: row::opt_int(row, 9)?,
    })
}

/// Idempotent add/remove/list for `artifact_references`.
pub struct ArtifactReferences<'a> {
    db: &'a Database,
}

impl<'a> ArtifactReferences<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Adds a reference, returning the existing id when the tuple is already present.
    pub async fn add(
        &self,
        artifact_id: &str,
        owner_type: &str,
        owner_id: &str,
        purpose: &str,
    ) -> Result<String, DbError> {
        let artifact_id = artifact_id.to_owned();
        let owner_type = owner_type.to_owned();
        let owner_id = owner_id.to_owned();
        let purpose = purpose.to_owned();
        let id = uuid::Uuid::new_v4().to_string();
        self.db
            .transaction(move |tx| {
                tx.execute(
                    "INSERT INTO artifact_references (id, artifact_id, owner_type, owner_id, purpose, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (artifact_id, owner_type, owner_id, purpose) DO NOTHING",
                    params![id, artifact_id, owner_type, owner_id, purpose, now_unix()],
                )?;
                let stored = tx.query_row(
                    "SELECT id FROM artifact_references WHERE artifact_id = ?1 AND owner_type = ?2 AND owner_id = ?3 AND purpose = ?4",
                    params![artifact_id, owner_type, owner_id, purpose],
                    |row| row.get(0),
                )?;
                Ok(stored)
            })
            .await
    }

    /// Removes one reference.
    pub async fn remove(
        &self,
        artifact_id: &str,
        owner_type: &str,
        owner_id: &str,
        purpose: &str,
    ) -> Result<bool, DbError> {
        let artifact_id = artifact_id.to_owned();
        let owner_type = owner_type.to_owned();
        let owner_id = owner_id.to_owned();
        let purpose = purpose.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM artifact_references WHERE artifact_id = ?1 AND owner_type = ?2 AND owner_id = ?3 AND purpose = ?4",
                    params![artifact_id, owner_type, owner_id, purpose],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Drops every reference owned by one owner (instance delete, pack removal, ...).
    pub async fn remove_owner(&self, owner_type: &str, owner_id: &str) -> Result<usize, DbError> {
        let owner_type = owner_type.to_owned();
        let owner_id = owner_id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM artifact_references WHERE owner_type = ?1 AND owner_id = ?2",
                    params![owner_type, owner_id],
                )?;
                Ok(changed)
            })
            .await
    }

    /// Lists references to one artifact.
    pub async fn list_for_artifact(
        &self,
        artifact_id: &str,
    ) -> Result<Vec<ArtifactReferenceRecord>, DbError> {
        let artifact_id = artifact_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, artifact_id, owner_type, owner_id, purpose, created_at FROM artifact_references WHERE artifact_id = ?1 ORDER BY created_at, id",
                    params![artifact_id],
                    map_reference,
                )
            })
            .await
    }

    /// Lists references held by one owner.
    pub async fn list_for_owner(
        &self,
        owner_type: &str,
        owner_id: &str,
    ) -> Result<Vec<ArtifactReferenceRecord>, DbError> {
        let owner_type = owner_type.to_owned();
        let owner_id = owner_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, artifact_id, owner_type, owner_id, purpose, created_at FROM artifact_references WHERE owner_type = ?1 AND owner_id = ?2 ORDER BY created_at, id",
                    params![owner_type, owner_id],
                    map_reference,
                )
            })
            .await
    }

    /// Number of references pointing at an artifact.
    pub async fn count_for_artifact(&self, artifact_id: &str) -> Result<i64, DbError> {
        let artifact_id = artifact_id.to_owned();
        self.db
            .call(move |conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM artifact_references WHERE artifact_id = ?1",
                    params![artifact_id],
                    |row| row.get(0),
                )?)
            })
            .await
    }
}

fn map_reference(row: &Row<'_>) -> Result<ArtifactReferenceRecord, DbError> {
    Ok(ArtifactReferenceRecord {
        id: row::text(row, 0)?,
        artifact_id: row::text(row, 1)?,
        owner_type: row::text(row, 2)?,
        owner_id: row::text(row, 3)?,
        purpose: row::text(row, 4)?,
        created_at: row::int(row, 5)?,
    })
}

/// Verification history for artifacts.
pub struct ArtifactVerifications<'a> {
    db: &'a Database,
}

impl<'a> ArtifactVerifications<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Records a check and updates the artifact's current status in one transaction.
    pub async fn record(&self, record: &ArtifactVerificationRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .transaction(move |tx| {
                tx.execute(
                    "INSERT INTO artifact_verifications (id, artifact_id, algorithm, expected_hash, actual_hash, size_ok, status, checked_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        record.id,
                        record.artifact_id,
                        record.algorithm,
                        record.expected_hash,
                        record.actual_hash,
                        record.size_ok as i64,
                        record.status.as_str(),
                        record.checked_at,
                        record.error,
                    ],
                )?;
                tx.execute(
                    "UPDATE artifacts SET verification_status = ?2, verified_at = CASE WHEN ?2 = 'verified' THEN ?3 ELSE verified_at END WHERE id = ?1",
                    params![record.artifact_id, record.status.as_str(), record.checked_at],
                )?;
                Ok(())
            })
            .await
    }

    /// Lists the newest checks for one artifact.
    pub async fn list_for_artifact(
        &self,
        artifact_id: &str,
        limit: i64,
    ) -> Result<Vec<ArtifactVerificationRecord>, DbError> {
        let artifact_id = artifact_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, artifact_id, algorithm, expected_hash, actual_hash, size_ok, status, checked_at, error FROM artifact_verifications WHERE artifact_id = ?1 ORDER BY checked_at DESC, id LIMIT ?2",
                    params![artifact_id, limit],
                    map_verification,
                )
            })
            .await
    }

    /// Deletes one verification history row.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM artifact_verifications WHERE id = ?1",
                    params![id],
                )?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_verification(row: &Row<'_>) -> Result<ArtifactVerificationRecord, DbError> {
    Ok(ArtifactVerificationRecord {
        id: row::text(row, 0)?,
        artifact_id: row::text(row, 1)?,
        algorithm: row::text(row, 2)?,
        expected_hash: row::text(row, 3)?,
        actual_hash: row::opt_text(row, 4)?,
        size_ok: row::boolean(row, 5)?,
        status: row::value(row, 6)?,
        checked_at: row::int(row, 7)?,
        error: row::opt_text(row, 8)?,
    })
}

/// CRUD and priority ordering for `storage_roots`.
pub struct StorageRoots<'a> {
    db: &'a Database,
}

impl<'a> StorageRoots<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a root. Paths are unique.
    pub async fn insert(&self, record: &StorageRootRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO storage_roots (id, name, path, category, priority, enabled, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        record.id,
                        record.name,
                        record.path,
                        record.category.as_str(),
                        record.priority,
                        record.enabled as i64,
                        record.created_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates a root by id.
    pub async fn upsert(&self, record: &StorageRootRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO storage_roots (id, name, path, category, priority, enabled, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (id) DO UPDATE SET
                        name = excluded.name,
                        path = excluded.path,
                        category = excluded.category,
                        priority = excluded.priority,
                        enabled = excluded.enabled",
                    params![
                        record.id,
                        record.name,
                        record.path,
                        record.category.as_str(),
                        record.priority,
                        record.enabled as i64,
                        record.created_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one root.
    pub async fn get(&self, id: &str) -> Result<Option<StorageRootRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, name, path, category, priority, enabled, created_at FROM storage_roots WHERE id = ?1",
                    params![id],
                    map_root,
                )
            })
            .await
    }

    /// Lists every root, category then priority.
    pub async fn list(&self) -> Result<Vec<StorageRootRecord>, DbError> {
        self.db
            .call(|conn| {
                query_all(
                    conn,
                    "SELECT id, name, path, category, priority, enabled, created_at FROM storage_roots ORDER BY category, priority, name",
                    [],
                    map_root,
                )
            })
            .await
    }

    /// Enabled roots for one category, lowest priority first.
    pub async fn list_by_category(
        &self,
        category: StorageCategory,
    ) -> Result<Vec<StorageRootRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, name, path, category, priority, enabled, created_at FROM storage_roots WHERE category = ?1 AND enabled = 1 ORDER BY priority, name",
                    params![category.as_str()],
                    map_root,
                )
            })
            .await
    }

    /// The root the resolver should pick for one category.
    pub async fn best_for_category(
        &self,
        category: StorageCategory,
    ) -> Result<Option<StorageRootRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, name, path, category, priority, enabled, created_at FROM storage_roots WHERE category = ?1 AND enabled = 1 ORDER BY priority, name LIMIT 1",
                    params![category.as_str()],
                    map_root,
                )
            })
            .await
    }

    /// Enables or disables a root without deleting it.
    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE storage_roots SET enabled = ?2 WHERE id = ?1",
                    params![id, enabled as i64],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a root. Artifacts still pointing at it block the delete.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM storage_roots WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// Number of configured roots.
    pub async fn count(&self) -> Result<i64, DbError> {
        self.db
            .call(|conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM storage_roots", [], |row| row.get(0))?)
            })
            .await
    }
}

fn map_root(row: &Row<'_>) -> Result<StorageRootRecord, DbError> {
    Ok(StorageRootRecord {
        id: row::text(row, 0)?,
        name: row::text(row, 1)?,
        path: row::text(row, 2)?,
        category: row::value(row, 3)?,
        priority: row::int(row, 4)?,
        enabled: row::boolean(row, 5)?,
        created_at: row::int(row, 6)?,
    })
}

/// Relocation journal between storage roots.
pub struct StorageMigrations<'a> {
    db: &'a Database,
}

impl<'a> StorageMigrations<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a planned relocation.
    pub async fn insert(&self, record: &StorageMigrationRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO storage_migrations (id, source_root_id, target_root_id, status, moved_files, moved_bytes, created_at, started_at, finished_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        record.id,
                        record.source_root_id,
                        record.target_root_id,
                        record.status.as_str(),
                        record.moved_files,
                        record.moved_bytes,
                        record.created_at,
                        record.started_at,
                        record.finished_at,
                        record.error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one relocation.
    pub async fn get(&self, id: &str) -> Result<Option<StorageMigrationRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, source_root_id, target_root_id, status, moved_files, moved_bytes, created_at, started_at, finished_at, error FROM storage_migrations WHERE id = ?1",
                    params![id],
                    map_migration,
                )
            })
            .await
    }

    /// Relocations not in a terminal state, for resume after restart.
    pub async fn list_resumable(&self) -> Result<Vec<StorageMigrationRecord>, DbError> {
        self.db
            .call(|conn| {
                query_all(
                    conn,
                    "SELECT id, source_root_id, target_root_id, status, moved_files, moved_bytes, created_at, started_at, finished_at, error FROM storage_migrations WHERE status IN ('pending', 'running') ORDER BY created_at",
                    [],
                    map_migration,
                )
            })
            .await
    }

    /// Marks a relocation as running.
    pub async fn start(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE storage_migrations SET status = 'running', started_at = COALESCE(started_at, ?2) WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Records progress without changing state.
    pub async fn set_progress(
        &self,
        id: &str,
        moved_files: i64,
        moved_bytes: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE storage_migrations SET moved_files = ?2, moved_bytes = ?3 WHERE id = ?1",
                    params![id, moved_files, moved_bytes],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Marks a relocation complete.
    pub async fn complete(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE storage_migrations SET status = 'completed', finished_at = ?2, error = NULL WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Marks a relocation failed, keeping the reason.
    pub async fn fail(&self, id: &str, now: i64, error: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        let error = error.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE storage_migrations SET status = 'failed', finished_at = ?2, error = ?3 WHERE id = ?1",
                    params![id, now, error],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a relocation record once its outcome has been consumed.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM storage_migrations WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_migration(row: &Row<'_>) -> Result<StorageMigrationRecord, DbError> {
    Ok(StorageMigrationRecord {
        id: row::text(row, 0)?,
        source_root_id: row::text(row, 1)?,
        target_root_id: row::text(row, 2)?,
        status: row::value(row, 3)?,
        moved_files: row::int(row, 4)?,
        moved_bytes: row::int(row, 5)?,
        created_at: row::int(row, 6)?,
        started_at: row::opt_int(row, 7)?,
        finished_at: row::opt_int(row, 8)?,
        error: row::opt_text(row, 9)?,
    })
}
