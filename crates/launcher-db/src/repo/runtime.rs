//! Repositories for Java runtimes and the references that keep them installed.

use launcher_utils::now_unix;
use rusqlite::{Row, params};

use crate::Database;
use crate::DbError;
use crate::model::{RuntimeRecord, RuntimeReferenceRecord, VerificationStatus};
use crate::repo::{query_all, query_optional, row};

const SELECT_RUNTIME_BY_ID: &str = "SELECT id, vendor, version, major, arch, os, image_type, source, path, storage_root_id, verification_status, verified_at, created_at FROM runtimes WHERE id = ?1";

impl Database {
    /// Repository for Java runtimes.
    pub fn runtimes(&self) -> Runtimes<'_> {
        Runtimes::new(self)
    }

    /// Repository for runtime references.
    pub fn runtime_references(&self) -> RuntimeReferences<'_> {
        RuntimeReferences::new(self)
    }
}

/// CRUD and compatibility queries for `runtimes`.
pub struct Runtimes<'a> {
    db: &'a Database,
}

impl<'a> Runtimes<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a runtime. Identity `(vendor, version, arch, os, image_type)` is unique.
    pub async fn insert(&self, record: &RuntimeRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO runtimes (id, vendor, version, major, arch, os, image_type, source, path, storage_root_id, verification_status, verified_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        record.id,
                        record.vendor,
                        record.version,
                        record.major,
                        record.arch,
                        record.os,
                        record.image_type.as_str(),
                        record.source.as_str(),
                        record.path,
                        record.storage_root_id,
                        record.verification_status.as_str(),
                        record.verified_at,
                        record.created_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates a runtime by its identity, returning the stored id.
    pub async fn upsert(&self, record: &RuntimeRecord) -> Result<String, DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                let id = conn.query_row(
                    "INSERT INTO runtimes (id, vendor, version, major, arch, os, image_type, source, path, storage_root_id, verification_status, verified_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                     ON CONFLICT (vendor, version, arch, os, image_type) DO UPDATE SET
                        major = excluded.major,
                        source = excluded.source,
                        path = excluded.path,
                        storage_root_id = excluded.storage_root_id,
                        verification_status = excluded.verification_status,
                        verified_at = excluded.verified_at
                     RETURNING id",
                    params![
                        record.id,
                        record.vendor,
                        record.version,
                        record.major,
                        record.arch,
                        record.os,
                        record.image_type.as_str(),
                        record.source.as_str(),
                        record.path,
                        record.storage_root_id,
                        record.verification_status.as_str(),
                        record.verified_at,
                        record.created_at,
                    ],
                    |row| row.get::<_, String>(0),
                )?;
                Ok(id)
            })
            .await
    }

    /// Fetches one runtime.
    pub async fn get(&self, id: &str) -> Result<Option<RuntimeRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| query_optional(conn, SELECT_RUNTIME_BY_ID, params![id], map_runtime))
            .await
    }

    /// Finds a runtime by its natural identity.
    pub async fn get_by_identity(
        &self,
        vendor: &str,
        version: &str,
        arch: &str,
        os: &str,
        image_type: &str,
    ) -> Result<Option<RuntimeRecord>, DbError> {
        let vendor = vendor.to_owned();
        let version = version.to_owned();
        let arch = arch.to_owned();
        let os = os.to_owned();
        let image_type = image_type.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, vendor, version, major, arch, os, image_type, source, path, storage_root_id, verification_status, verified_at, created_at FROM runtimes WHERE vendor = ?1 AND version = ?2 AND arch = ?3 AND os = ?4 AND image_type = ?5 LIMIT 1",
                    params![vendor, version, arch, os, image_type],
                    map_runtime,
                )
            })
            .await
    }

    /// Lists every runtime.
    pub async fn list(&self) -> Result<Vec<RuntimeRecord>, DbError> {
        self.db
            .call(|conn| {
                query_all(
                    conn,
                    "SELECT id, vendor, version, major, arch, os, image_type, source, path, storage_root_id, verification_status, verified_at, created_at FROM runtimes ORDER BY major, vendor, version",
                    [],
                    map_runtime,
                )
            })
            .await
    }

    /// Verified runtimes for one Java major and platform, newest first.
    pub async fn list_for_target(
        &self,
        major: i64,
        arch: &str,
        os: &str,
    ) -> Result<Vec<RuntimeRecord>, DbError> {
        let arch = arch.to_owned();
        let os = os.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, vendor, version, major, arch, os, image_type, source, path, storage_root_id, verification_status, verified_at, created_at FROM runtimes WHERE major = ?1 AND arch = ?2 AND os = ?3 AND verification_status = 'verified' ORDER BY version DESC, id",
                    params![major, arch, os],
                    map_runtime,
                )
            })
            .await
    }

    /// Updates the verification columns.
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
                    "UPDATE runtimes SET verification_status = ?2, verified_at = CASE WHEN ?2 = 'verified' THEN ?3 ELSE verified_at END WHERE id = ?1",
                    params![id, status.as_str(), now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a runtime. References cascade.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute("DELETE FROM runtimes WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// Number of registered runtimes.
    pub async fn count(&self) -> Result<i64, DbError> {
        self.db
            .call(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM runtimes", [], |row| row.get(0))?))
            .await
    }
}

fn map_runtime(row: &Row<'_>) -> Result<RuntimeRecord, DbError> {
    Ok(RuntimeRecord {
        id: row::text(row, 0)?,
        vendor: row::text(row, 1)?,
        version: row::text(row, 2)?,
        major: row::int(row, 3)?,
        arch: row::text(row, 4)?,
        os: row::text(row, 5)?,
        image_type: row::value(row, 6)?,
        source: row::value(row, 7)?,
        path: row::text(row, 8)?,
        storage_root_id: row::opt_text(row, 9)?,
        verification_status: row::value(row, 10)?,
        verified_at: row::opt_int(row, 11)?,
        created_at: row::int(row, 12)?,
    })
}

/// Idempotent add/remove/list for `runtime_references`.
pub struct RuntimeReferences<'a> {
    db: &'a Database,
}

impl<'a> RuntimeReferences<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Adds a reference, returning the existing id when it is already present.
    pub async fn add(
        &self,
        runtime_id: &str,
        owner_type: &str,
        owner_id: &str,
        purpose: &str,
    ) -> Result<String, DbError> {
        let runtime_id = runtime_id.to_owned();
        let owner_type = owner_type.to_owned();
        let owner_id = owner_id.to_owned();
        let purpose = purpose.to_owned();
        let id = uuid::Uuid::new_v4().to_string();
        self.db
            .transaction(move |tx| {
                tx.execute(
                    "INSERT INTO runtime_references (id, runtime_id, owner_type, owner_id, purpose, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (runtime_id, owner_type, owner_id, purpose) DO NOTHING",
                    params![id, runtime_id, owner_type, owner_id, purpose, now_unix()],
                )?;
                let stored = tx.query_row(
                    "SELECT id FROM runtime_references WHERE runtime_id = ?1 AND owner_type = ?2 AND owner_id = ?3 AND purpose = ?4",
                    params![runtime_id, owner_type, owner_id, purpose],
                    |row| row.get(0),
                )?;
                Ok(stored)
            })
            .await
    }

    /// Removes one reference.
    pub async fn remove(
        &self,
        runtime_id: &str,
        owner_type: &str,
        owner_id: &str,
        purpose: &str,
    ) -> Result<bool, DbError> {
        let runtime_id = runtime_id.to_owned();
        let owner_type = owner_type.to_owned();
        let owner_id = owner_id.to_owned();
        let purpose = purpose.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM runtime_references WHERE runtime_id = ?1 AND owner_type = ?2 AND owner_id = ?3 AND purpose = ?4",
                    params![runtime_id, owner_type, owner_id, purpose],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Drops every reference owned by one owner.
    pub async fn remove_owner(&self, owner_type: &str, owner_id: &str) -> Result<usize, DbError> {
        let owner_type = owner_type.to_owned();
        let owner_id = owner_id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM runtime_references WHERE owner_type = ?1 AND owner_id = ?2",
                    params![owner_type, owner_id],
                )?;
                Ok(changed)
            })
            .await
    }

    /// Lists references to one runtime.
    pub async fn list_for_runtime(
        &self,
        runtime_id: &str,
    ) -> Result<Vec<RuntimeReferenceRecord>, DbError> {
        let runtime_id = runtime_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, runtime_id, owner_type, owner_id, purpose, created_at FROM runtime_references WHERE runtime_id = ?1 ORDER BY created_at, id",
                    params![runtime_id],
                    map_reference,
                )
            })
            .await
    }

    /// Number of references holding a runtime.
    pub async fn count_for_runtime(&self, runtime_id: &str) -> Result<i64, DbError> {
        let runtime_id = runtime_id.to_owned();
        self.db
            .call(move |conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM runtime_references WHERE runtime_id = ?1",
                    params![runtime_id],
                    |row| row.get(0),
                )?)
            })
            .await
    }
}

fn map_reference(row: &Row<'_>) -> Result<RuntimeReferenceRecord, DbError> {
    Ok(RuntimeReferenceRecord {
        id: row::text(row, 0)?,
        runtime_id: row::text(row, 1)?,
        owner_type: row::text(row, 2)?,
        owner_id: row::text(row, 3)?,
        purpose: row::text(row, 4)?,
        created_at: row::int(row, 5)?,
    })
}
