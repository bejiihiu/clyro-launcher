//! Audit helpers for `storage_migrations`.
//!
//! The relocation workflow writes its row through these helpers so every stage
//! is visible in one place: planned, running, progress, completed, failed or
//! rolled back. They are intentionally thin wrappers over the launcher-db
//! repository; recovery is the only place that needs raw SQL for a status the
//! generic repository does not expose.

use launcher_db::{Database, StorageMigrationRecord, StorageMigrationState};

use crate::error::StorageError;

/// Validated plan for one relocation audit row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlan {
    /// New migration id.
    pub id: String,
    /// Root being moved.
    pub source_root_id: String,
    /// Root that will serve the target.
    pub target_root_id: String,
    /// Unix seconds when the plan was made.
    pub created_at: i64,
}

impl MigrationPlan {
    /// Build and validate a plan.
    pub fn new(
        id: impl Into<String>,
        source_root_id: impl Into<String>,
        target_root_id: impl Into<String>,
        created_at: i64,
    ) -> Result<Self, StorageError> {
        let plan = Self {
            id: id.into(),
            source_root_id: source_root_id.into(),
            target_root_id: target_root_id.into(),
            created_at,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// Reject empty ids and a self-move.
    pub fn validate(&self) -> Result<(), StorageError> {
        if self.id.is_empty() {
            return Err(StorageError::InvalidReference {
                reason: "migration id is empty".to_owned(),
            });
        }
        if self.source_root_id.is_empty() || self.target_root_id.is_empty() {
            return Err(StorageError::InvalidRoot {
                root: String::new(),
                reason: "relocation roots must not be empty".to_owned(),
            });
        }
        if self.source_root_id == self.target_root_id {
            return Err(StorageError::InvalidRoot {
                root: self.source_root_id.clone(),
                reason: "source and target root ids must differ".to_owned(),
            });
        }
        Ok(())
    }
}

/// Audit operations over `storage_migrations`.
#[derive(Debug, Clone)]
pub struct MigrationAudit {
    database: Database,
}

impl MigrationAudit {
    /// Wrap a database handle.
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    /// Database handle.
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Insert a pending row.
    pub async fn plan(&self, plan: &MigrationPlan) -> Result<(), StorageError> {
        plan.validate()?;
        self.database
            .storage_migrations()
            .insert(&StorageMigrationRecord {
                id: plan.id.clone(),
                source_root_id: plan.source_root_id.clone(),
                target_root_id: plan.target_root_id.clone(),
                status: StorageMigrationState::Pending,
                moved_files: 0,
                moved_bytes: 0,
                created_at: plan.created_at,
                started_at: None,
                finished_at: None,
                error: None,
            })
            .await?;
        Ok(())
    }

    /// Mark a planned row running.
    pub async fn start(&self, id: &str, now: i64) -> Result<(), StorageError> {
        if !self.database.storage_migrations().start(id, now).await? {
            return Err(StorageError::MigrationNotFound { id: id.to_owned() });
        }
        Ok(())
    }

    /// Record counters without changing state.
    pub async fn progress(
        &self,
        id: &str,
        moved_files: u64,
        moved_bytes: u64,
    ) -> Result<(), StorageError> {
        let files = i64::try_from(moved_files).unwrap_or(i64::MAX);
        let bytes = i64::try_from(moved_bytes).unwrap_or(i64::MAX);
        if !self
            .database
            .storage_migrations()
            .set_progress(id, files, bytes)
            .await?
        {
            return Err(StorageError::MigrationNotFound { id: id.to_owned() });
        }
        Ok(())
    }

    /// Mark a row completed.
    pub async fn complete(&self, id: &str, now: i64) -> Result<(), StorageError> {
        if !self.database.storage_migrations().complete(id, now).await? {
            return Err(StorageError::MigrationNotFound { id: id.to_owned() });
        }
        Ok(())
    }

    /// Mark a row failed while keeping the reason.
    pub async fn fail(&self, id: &str, now: i64, reason: &str) -> Result<(), StorageError> {
        if !self
            .database
            .storage_migrations()
            .fail(id, now, reason)
            .await?
        {
            return Err(StorageError::MigrationNotFound { id: id.to_owned() });
        }
        Ok(())
    }

    /// Mark a row rolled back after the caller removed its partial target.
    pub async fn rollback(&self, id: &str, now: i64) -> Result<(), StorageError> {
        let id = id.to_owned();
        let lookup = id.clone();
        let changed = self
            .database
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE storage_migrations SET status = 'rolled_back', finished_at = ?2, error = NULL WHERE id = ?1",
                    (id, now),
                )?;
                Ok(changed > 0)
            })
            .await?;
        if !changed {
            return Err(StorageError::MigrationNotFound { id: lookup });
        }
        Ok(())
    }

    /// Rows in pending/running state, oldest first.
    pub async fn resumable(&self) -> Result<Vec<StorageMigrationRecord>, StorageError> {
        self.database
            .storage_migrations()
            .list_resumable()
            .await
            .map_err(Into::into)
    }

    /// Newest rows first, capped by `limit`.
    pub async fn history(&self, limit: i64) -> Result<Vec<StorageMigrationRecord>, StorageError> {
        let limit = limit.max(0);
        self.database
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, source_root_id, target_root_id, status, moved_files, moved_bytes, created_at, started_at, finished_at, error FROM storage_migrations ORDER BY created_at DESC, id DESC LIMIT ?1",
                )?;
                let mut rows = stmt.query((limit,))?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    let status_text: String = row.get(3)?;
                    let status = status_text.parse::<StorageMigrationState>()?;
                    out.push(StorageMigrationRecord {
                        id: row.get(0)?,
                        source_root_id: row.get(1)?,
                        target_root_id: row.get(2)?,
                        status,
                        moved_files: row.get(4)?,
                        moved_bytes: row.get(5)?,
                        created_at: row.get(6)?,
                        started_at: row.get(7)?,
                        finished_at: row.get(8)?,
                        error: row.get(9)?,
                    });
                }
                Ok(out)
            })
            .await
            .map_err(Into::into)
    }

    /// Close out rows a dead process left in pending/running.
    ///
    /// A row is considered stale when it has been in that state for at least
    /// `stale_after_seconds`. Returns the ids that were failed.
    pub async fn recover_interrupted(
        &self,
        now: i64,
        stale_after_seconds: i64,
    ) -> Result<Vec<String>, StorageError> {
        let mut recovered = Vec::new();
        for row in self.resumable().await? {
            let since = row.started_at.unwrap_or(row.created_at);
            if now.saturating_sub(since) < stale_after_seconds {
                continue;
            }
            self.database
                .storage_migrations()
                .fail(
                    &row.id,
                    now,
                    "relocation was interrupted before it finished",
                )
                .await?;
            recovered.push(row.id);
        }
        Ok(recovered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_db::StorageRootRecord;

    async fn fixture() -> (Database, MigrationAudit) {
        let db = Database::open_in_memory().expect("db");
        let now = launcher_utils::now_unix();
        for (id, category) in [
            ("source", launcher_db::StorageCategory::Objects),
            ("target", launcher_db::StorageCategory::Objects),
        ] {
            db.storage_roots()
                .upsert(&StorageRootRecord {
                    id: id.to_owned(),
                    name: id.to_owned(),
                    path: format!("C:/{id}"),
                    category,
                    priority: 0,
                    enabled: true,
                    created_at: now,
                })
                .await
                .expect("root");
        }
        let audit = MigrationAudit::new(db.clone());
        (db, audit)
    }

    #[tokio::test]
    async fn lifecycle_and_history_are_consistent() {
        let (_db, audit) = fixture().await;
        let now = launcher_utils::now_unix();
        let plan = MigrationPlan::new("m1", "source", "target", now).expect("plan");
        audit.plan(&plan).await.expect("insert");
        audit.start("m1", now + 1).await.expect("start");
        audit.progress("m1", 2, 10).await.expect("progress");
        audit.complete("m1", now + 2).await.expect("complete");
        let history = audit.history(10).await.expect("history");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, StorageMigrationState::Completed);
        assert_eq!(history[0].moved_files, 2);
    }

    #[tokio::test]
    async fn interrupted_running_row_is_failed() {
        let (_db, audit) = fixture().await;
        let now = launcher_utils::now_unix();
        audit
            .plan(&MigrationPlan::new("m1", "source", "target", now - 1_000).expect("plan"))
            .await
            .expect("insert");
        audit.start("m1", now - 1_000).await.expect("start");
        let recovered = audit.recover_interrupted(now, 60).await.expect("recover");
        assert_eq!(recovered, vec!["m1".to_owned()]);
        assert!(audit.resumable().await.expect("resumable").is_empty());
    }

    #[tokio::test]
    async fn self_move_is_rejected() {
        assert!(MigrationPlan::new("m1", "same", "same", 0).is_err());
    }
}
