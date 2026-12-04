//! Repositories for maintenance jobs: garbage collection and backups.

use rusqlite::{Row, params};

use crate::Database;
use crate::DbError;
use crate::model::{BackupJobRecord, GcJobRecord, JobState};
use crate::repo::{query_all, query_optional, row};

impl Database {
    /// Repository for garbage collection jobs.
    pub fn gc_jobs(&self) -> GcJobs<'_> {
        GcJobs::new(self)
    }

    /// Repository for backup jobs.
    pub fn backup_jobs(&self) -> BackupJobs<'_> {
        BackupJobs::new(self)
    }
}

/// CRUD and a single-runner claim for `gc_jobs`.
pub struct GcJobs<'a> {
    db: &'a Database,
}

impl<'a> GcJobs<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Queues a GC job.
    pub async fn insert(&self, record: &GcJobRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO gc_jobs (id, kind, state, dry_run, grace_seconds, candidate_count, deleted_count, reclaimed_bytes, report_json, created_at, started_at, finished_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        record.id,
                        record.kind.as_str(),
                        record.state.as_str(),
                        record.dry_run as i64,
                        record.grace_seconds,
                        record.candidate_count,
                        record.deleted_count,
                        record.reclaimed_bytes,
                        record.report_json,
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

    /// Fetches one job.
    pub async fn get(&self, id: &str) -> Result<Option<GcJobRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, kind, state, dry_run, grace_seconds, candidate_count, deleted_count, reclaimed_bytes, report_json, created_at, started_at, finished_at, error FROM gc_jobs WHERE id = ?1",
                    params![id],
                    map_gc,
                )
            })
            .await
    }

    /// Lists the newest jobs first.
    pub async fn list_recent(&self, limit: i64) -> Result<Vec<GcJobRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, kind, state, dry_run, grace_seconds, candidate_count, deleted_count, reclaimed_bytes, report_json, created_at, started_at, finished_at, error FROM gc_jobs ORDER BY created_at DESC, id LIMIT ?1",
                    params![limit],
                    map_gc,
                )
            })
            .await
    }

    /// Lists jobs in one state.
    pub async fn list_by_state(&self, state: JobState) -> Result<Vec<GcJobRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, kind, state, dry_run, grace_seconds, candidate_count, deleted_count, reclaimed_bytes, report_json, created_at, started_at, finished_at, error FROM gc_jobs WHERE state = ?1 ORDER BY created_at",
                    params![state.as_str()],
                    map_gc,
                )
            })
            .await
    }

    /// Claims the oldest queued job, but only when no GC job is already running.
    ///
    /// A partial unique index also enforces the single-runner rule at the storage level.
    pub async fn claim_next(&self, now: i64) -> Result<Option<GcJobRecord>, DbError> {
        self.db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "UPDATE gc_jobs
                     SET state = 'running', started_at = COALESCE(started_at, ?1)
                     WHERE id = (
                         SELECT id FROM gc_jobs
                         WHERE state = 'queued'
                           AND NOT EXISTS (SELECT 1 FROM gc_jobs WHERE state = 'running')
                         ORDER BY created_at, id
                         LIMIT 1
                     )
                     RETURNING id, kind, state, dry_run, grace_seconds, candidate_count, deleted_count, reclaimed_bytes, report_json, created_at, started_at, finished_at, error",
                )?;
                let mut rows = stmt.query(params![now])?;
                match rows.next()? {
                    Some(row) => Ok(Some(map_gc(row)?)),
                    None => Ok(None),
                }
            })
            .await
    }

    /// Marks a job running.
    pub async fn start(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE gc_jobs SET state = 'running', started_at = COALESCE(started_at, ?2) WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Completes a job and stores its counters/report.
    pub async fn complete(
        &self,
        id: &str,
        now: i64,
        candidate_count: i64,
        deleted_count: i64,
        reclaimed_bytes: i64,
        report_json: Option<&str>,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        let report_json = report_json.map(str::to_owned);
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE gc_jobs SET state = 'completed', finished_at = ?2, candidate_count = ?3, deleted_count = ?4, reclaimed_bytes = ?5, report_json = ?6, error = NULL WHERE id = ?1",
                    params![id, now, candidate_count, deleted_count, reclaimed_bytes, report_json],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Fails a job with a reason.
    pub async fn fail(&self, id: &str, now: i64, error: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        let error = error.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE gc_jobs SET state = 'failed', finished_at = ?2, error = ?3 WHERE id = ?1",
                    params![id, now, error],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Cancels a job.
    pub async fn cancel(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE gc_jobs SET state = 'cancelled', finished_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a finished job row.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute("DELETE FROM gc_jobs WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_gc(row: &Row<'_>) -> Result<GcJobRecord, DbError> {
    Ok(GcJobRecord {
        id: row::text(row, 0)?,
        kind: row::value(row, 1)?,
        state: row::value(row, 2)?,
        dry_run: row::boolean(row, 3)?,
        grace_seconds: row::int(row, 4)?,
        candidate_count: row::int(row, 5)?,
        deleted_count: row::int(row, 6)?,
        reclaimed_bytes: row::int(row, 7)?,
        report_json: row::opt_text(row, 8)?,
        created_at: row::int(row, 9)?,
        started_at: row::opt_int(row, 10)?,
        finished_at: row::opt_int(row, 11)?,
        error: row::opt_text(row, 12)?,
    })
}

/// CRUD and lifecycle for `backup_jobs`.
pub struct BackupJobs<'a> {
    db: &'a Database,
}

impl<'a> BackupJobs<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Queues a backup job.
    pub async fn insert(&self, record: &BackupJobRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO backup_jobs (id, instance_id, kind, state, destination, size_bytes, created_at, started_at, finished_at, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        record.id,
                        record.instance_id,
                        record.kind.as_str(),
                        record.state.as_str(),
                        record.destination,
                        record.size_bytes,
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

    /// Fetches one backup job.
    pub async fn get(&self, id: &str) -> Result<Option<BackupJobRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, instance_id, kind, state, destination, size_bytes, created_at, started_at, finished_at, error FROM backup_jobs WHERE id = ?1",
                    params![id],
                    map_backup,
                )
            })
            .await
    }

    /// Lists backups of one instance, newest first.
    pub async fn list_by_instance(
        &self,
        instance_id: &str,
    ) -> Result<Vec<BackupJobRecord>, DbError> {
        let instance_id = instance_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, instance_id, kind, state, destination, size_bytes, created_at, started_at, finished_at, error FROM backup_jobs WHERE instance_id = ?1 ORDER BY created_at DESC, id",
                    params![instance_id],
                    map_backup,
                )
            })
            .await
    }

    /// Lists jobs in one state.
    pub async fn list_by_state(&self, state: JobState) -> Result<Vec<BackupJobRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, instance_id, kind, state, destination, size_bytes, created_at, started_at, finished_at, error FROM backup_jobs WHERE state = ?1 ORDER BY created_at",
                    params![state.as_str()],
                    map_backup,
                )
            })
            .await
    }

    /// Marks a backup running.
    pub async fn start(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE backup_jobs SET state = 'running', started_at = COALESCE(started_at, ?2) WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Completes a backup with its final size.
    pub async fn complete(&self, id: &str, now: i64, size_bytes: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE backup_jobs SET state = 'completed', finished_at = ?2, size_bytes = ?3, error = NULL WHERE id = ?1",
                    params![id, now, size_bytes],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Fails a backup with a reason.
    pub async fn fail(&self, id: &str, now: i64, error: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        let error = error.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE backup_jobs SET state = 'failed', finished_at = ?2, error = ?3 WHERE id = ?1",
                    params![id, now, error],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Cancels a backup.
    pub async fn cancel(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE backup_jobs SET state = 'cancelled', finished_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a job row.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute("DELETE FROM backup_jobs WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_backup(row: &Row<'_>) -> Result<BackupJobRecord, DbError> {
    Ok(BackupJobRecord {
        id: row::text(row, 0)?,
        instance_id: row::opt_text(row, 1)?,
        kind: row::value(row, 2)?,
        state: row::value(row, 3)?,
        destination: row::text(row, 4)?,
        size_bytes: row::opt_int(row, 5)?,
        created_at: row::int(row, 6)?,
        started_at: row::opt_int(row, 7)?,
        finished_at: row::opt_int(row, 8)?,
        error: row::opt_text(row, 9)?,
    })
}
