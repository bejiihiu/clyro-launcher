//! Repositories for download sessions and their resumable tasks.

use rusqlite::{Row, params};

use crate::Database;
use crate::DbError;
use crate::model::{
    DownloadSessionRecord, DownloadSessionState, DownloadState, DownloadTaskRecord,
};
use crate::repo::{query_all, query_optional, row};

const SELECT_TASK_BY_ID: &str = "SELECT id, session_id, url, destination, expected_size, expected_sha1, expected_sha256, priority, state, downloaded_bytes, attempts, created_at, updated_at, started_at, completed_at, last_error FROM download_tasks WHERE id = ?1";

const SELECT_ALL_TASKS: &str = "SELECT id, session_id, url, destination, expected_size, expected_sha1, expected_sha256, priority, state, downloaded_bytes, attempts, created_at, updated_at, started_at, completed_at, last_error FROM download_tasks ORDER BY created_at, id";

impl Database {
    /// Repository for download tasks.
    pub fn download_tasks(&self) -> DownloadTasks<'_> {
        DownloadTasks::new(self)
    }

    /// Repository for download sessions.
    pub fn download_sessions(&self) -> DownloadSessions<'_> {
        DownloadSessions::new(self)
    }
}

/// CRUD, claim and resume queries for `download_tasks`.
pub struct DownloadTasks<'a> {
    db: &'a Database,
}

impl<'a> DownloadTasks<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a task. `destination` is unique, so a duplicate fails.
    pub async fn insert(&self, record: &DownloadTaskRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO download_tasks (id, session_id, url, destination, expected_size, expected_sha1, expected_sha256, priority, state, downloaded_bytes, attempts, created_at, updated_at, started_at, completed_at, last_error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                    params![
                        record.id,
                        record.session_id,
                        record.url,
                        record.destination,
                        record.expected_size,
                        record.expected_sha1,
                        record.expected_sha256,
                        record.priority.as_str(),
                        record.state.as_str(),
                        record.downloaded_bytes,
                        record.attempts,
                        record.created_at,
                        record.updated_at,
                        record.started_at,
                        record.completed_at,
                        record.last_error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or replaces a task by destination, resetting it for a new attempt.
    pub async fn upsert(&self, record: &DownloadTaskRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO download_tasks (id, session_id, url, destination, expected_size, expected_sha1, expected_sha256, priority, state, downloaded_bytes, attempts, created_at, updated_at, started_at, completed_at, last_error) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                     ON CONFLICT (destination) DO UPDATE SET
                        session_id = excluded.session_id,
                        url = excluded.url,
                        expected_size = excluded.expected_size,
                        expected_sha1 = excluded.expected_sha1,
                        expected_sha256 = excluded.expected_sha256,
                        priority = excluded.priority,
                        state = excluded.state,
                        downloaded_bytes = excluded.downloaded_bytes,
                        attempts = excluded.attempts,
                        updated_at = excluded.updated_at,
                        started_at = excluded.started_at,
                        completed_at = excluded.completed_at,
                        last_error = excluded.last_error",
                    params![
                        record.id,
                        record.session_id,
                        record.url,
                        record.destination,
                        record.expected_size,
                        record.expected_sha1,
                        record.expected_sha256,
                        record.priority.as_str(),
                        record.state.as_str(),
                        record.downloaded_bytes,
                        record.attempts,
                        record.created_at,
                        record.updated_at,
                        record.started_at,
                        record.completed_at,
                        record.last_error,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one task.
    pub async fn get(&self, id: &str) -> Result<Option<DownloadTaskRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| query_optional(conn, SELECT_TASK_BY_ID, params![id], map_task))
            .await
    }

    /// Fetches the task for a destination path. This is the download manager's dedupe key.
    pub async fn get_by_destination(
        &self,
        destination: &str,
    ) -> Result<Option<DownloadTaskRecord>, DbError> {
        let destination = destination.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, session_id, url, destination, expected_size, expected_sha1, expected_sha256, priority, state, downloaded_bytes, attempts, created_at, updated_at, started_at, completed_at, last_error FROM download_tasks WHERE destination = ?1",
                    params![destination],
                    map_task,
                )
            })
            .await
    }

    /// Lists every task.
    pub async fn list(&self) -> Result<Vec<DownloadTaskRecord>, DbError> {
        self.db
            .call(|conn| query_all(conn, SELECT_ALL_TASKS, params![], map_task))
            .await
    }

    /// Lists tasks of one session.
    pub async fn list_by_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<DownloadTaskRecord>, DbError> {
        let session_id = session_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, session_id, url, destination, expected_size, expected_sha1, expected_sha256, priority, state, downloaded_bytes, attempts, created_at, updated_at, started_at, completed_at, last_error FROM download_tasks WHERE session_id = ?1 ORDER BY created_at, id",
                    params![session_id],
                    map_task,
                )
            })
            .await
    }

    /// Tasks that can be resumed after a restart: queued, paused, or a stale running row.
    pub async fn list_resumable(
        &self,
        stale_before: i64,
        limit: i64,
    ) -> Result<Vec<DownloadTaskRecord>, DbError> {
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, session_id, url, destination, expected_size, expected_sha1, expected_sha256, priority, state, downloaded_bytes, attempts, created_at, updated_at, started_at, completed_at, last_error
                     FROM download_tasks
                     WHERE state = 'queued' OR state = 'paused' OR (state = 'running' AND updated_at < ?1)
                     ORDER BY CASE priority WHEN 'critical' THEN 0 WHEN 'normal' THEN 1 ELSE 2 END, created_at, id
                     LIMIT ?2",
                    params![stale_before, limit],
                    map_task,
                )
            })
            .await
    }

    /// Atomically takes the next queued task and marks it running.
    ///
    /// The UPDATE ... RETURNING runs as one statement, so eight concurrent workers cannot
    /// claim the same row twice.
    pub async fn claim_next(&self, now: i64) -> Result<Option<DownloadTaskRecord>, DbError> {
        self.db
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "UPDATE download_tasks
                     SET state = 'running',
                         started_at = COALESCE(started_at, ?1),
                         updated_at = ?1,
                         attempts = attempts + 1,
                         last_error = NULL
                     WHERE id = (
                         SELECT id FROM download_tasks
                         WHERE state = 'queued'
                         ORDER BY CASE priority WHEN 'critical' THEN 0 WHEN 'normal' THEN 1 ELSE 2 END, created_at, id
                         LIMIT 1
                     )
                     RETURNING id, session_id, url, destination, expected_size, expected_sha1, expected_sha256, priority, state, downloaded_bytes, attempts, created_at, updated_at, started_at, completed_at, last_error",
                )?;
                let mut rows = stmt.query(params![now])?;
                match rows.next()? {
                    Some(row) => Ok(Some(map_task(row)?)),
                    None => Ok(None),
                }
            })
            .await
    }

    /// Moves a task to a new state, stamping start/finish timestamps as needed.
    pub async fn set_state(
        &self,
        id: &str,
        state: DownloadState,
        now: i64,
        error: Option<&str>,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        let error = error.map(str::to_owned);
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE download_tasks
                     SET state = ?2,
                         updated_at = ?3,
                         last_error = ?4,
                         started_at = CASE WHEN ?2 = 'running' AND started_at IS NULL THEN ?3 ELSE started_at END,
                         completed_at = CASE WHEN ?2 = 'completed' THEN ?3 ELSE completed_at END
                     WHERE id = ?1",
                    params![id, state.as_str(), now, error],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Stores the resume offset.
    pub async fn mark_progress(
        &self,
        id: &str,
        downloaded_bytes: i64,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE download_tasks SET downloaded_bytes = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, downloaded_bytes, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a task row.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM download_tasks WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    /// Removes finished tasks older than `before`, keeping the queue small.
    pub async fn clear_finished(&self, before: i64) -> Result<usize, DbError> {
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "DELETE FROM download_tasks WHERE state IN ('completed', 'failed', 'cancelled') AND updated_at < ?1",
                    params![before],
                )?;
                Ok(changed)
            })
            .await
    }

    /// Task count for one state.
    pub async fn count_by_state(&self, state: DownloadState) -> Result<i64, DbError> {
        self.db
            .call(move |conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM download_tasks WHERE state = ?1",
                    params![state.as_str()],
                    |row| row.get(0),
                )?)
            })
            .await
    }
}

fn map_task(row: &Row<'_>) -> Result<DownloadTaskRecord, DbError> {
    Ok(DownloadTaskRecord {
        id: row::text(row, 0)?,
        session_id: row::opt_text(row, 1)?,
        url: row::text(row, 2)?,
        destination: row::text(row, 3)?,
        expected_size: row::opt_int(row, 4)?,
        expected_sha1: row::opt_text(row, 5)?,
        expected_sha256: row::opt_text(row, 6)?,
        priority: row::value(row, 7)?,
        state: row::value(row, 8)?,
        downloaded_bytes: row::int(row, 9)?,
        attempts: row::int(row, 10)?,
        created_at: row::int(row, 11)?,
        updated_at: row::int(row, 12)?,
        started_at: row::opt_int(row, 13)?,
        completed_at: row::opt_int(row, 14)?,
        last_error: row::opt_text(row, 15)?,
    })
}

/// CRUD and aggregate counters for `download_sessions`.
pub struct DownloadSessions<'a> {
    db: &'a Database,
}

impl<'a> DownloadSessions<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// Inserts a session.
    pub async fn insert(&self, record: &DownloadSessionRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO download_sessions (id, owner_type, owner_id, status, total_tasks, completed_tasks, total_bytes, downloaded_bytes, created_at, updated_at, finished_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        record.id,
                        record.owner_type,
                        record.owner_id,
                        record.status.as_str(),
                        record.total_tasks,
                        record.completed_tasks,
                        record.total_bytes,
                        record.downloaded_bytes,
                        record.created_at,
                        record.updated_at,
                        record.finished_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Inserts or updates a session by id.
    pub async fn upsert(&self, record: &DownloadSessionRecord) -> Result<(), DbError> {
        let record = record.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO download_sessions (id, owner_type, owner_id, status, total_tasks, completed_tasks, total_bytes, downloaded_bytes, created_at, updated_at, finished_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT (id) DO UPDATE SET
                        owner_type = excluded.owner_type,
                        owner_id = excluded.owner_id,
                        status = excluded.status,
                        total_tasks = excluded.total_tasks,
                        completed_tasks = excluded.completed_tasks,
                        total_bytes = excluded.total_bytes,
                        downloaded_bytes = excluded.downloaded_bytes,
                        updated_at = excluded.updated_at,
                        finished_at = excluded.finished_at",
                    params![
                        record.id,
                        record.owner_type,
                        record.owner_id,
                        record.status.as_str(),
                        record.total_tasks,
                        record.completed_tasks,
                        record.total_bytes,
                        record.downloaded_bytes,
                        record.created_at,
                        record.updated_at,
                        record.finished_at,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Fetches one session.
    pub async fn get(&self, id: &str) -> Result<Option<DownloadSessionRecord>, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                query_optional(
                    conn,
                    "SELECT id, owner_type, owner_id, status, total_tasks, completed_tasks, total_bytes, downloaded_bytes, created_at, updated_at, finished_at FROM download_sessions WHERE id = ?1",
                    params![id],
                    map_session,
                )
            })
            .await
    }

    /// Lists sessions of one owner.
    pub async fn list_by_owner(
        &self,
        owner_type: &str,
        owner_id: &str,
    ) -> Result<Vec<DownloadSessionRecord>, DbError> {
        let owner_type = owner_type.to_owned();
        let owner_id = owner_id.to_owned();
        self.db
            .call(move |conn| {
                query_all(
                    conn,
                    "SELECT id, owner_type, owner_id, status, total_tasks, completed_tasks, total_bytes, downloaded_bytes, created_at, updated_at, finished_at FROM download_sessions WHERE owner_type = ?1 AND owner_id = ?2 ORDER BY created_at, id",
                    params![owner_type, owner_id],
                    map_session,
                )
            })
            .await
    }

    /// Recomputes task counters from the task table.
    pub async fn refresh_counts(&self, id: &str, now: i64) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE download_sessions SET
                        total_tasks = (SELECT COUNT(*) FROM download_tasks WHERE session_id = ?1),
                        completed_tasks = (SELECT COUNT(*) FROM download_tasks WHERE session_id = ?1 AND state = 'completed'),
                        total_bytes = (SELECT SUM(expected_size) FROM download_tasks WHERE session_id = ?1),
                        downloaded_bytes = (SELECT COALESCE(SUM(downloaded_bytes), 0) FROM download_tasks WHERE session_id = ?1),
                        updated_at = ?2
                     WHERE id = ?1",
                    params![id, now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Moves a session to a new state, stamping `finished_at` for terminal states.
    pub async fn set_status(
        &self,
        id: &str,
        status: DownloadSessionState,
        now: i64,
    ) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed = conn.execute(
                    "UPDATE download_sessions SET status = ?2, updated_at = ?3, finished_at = CASE WHEN ?2 IN ('completed', 'failed', 'cancelled') THEN ?3 ELSE finished_at END WHERE id = ?1",
                    params![id, status.as_str(), now],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    /// Deletes a session. Tasks keep existing with `session_id = NULL`.
    pub async fn delete(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_owned();
        self.db
            .call(move |conn| {
                let changed =
                    conn.execute("DELETE FROM download_sessions WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }
}

fn map_session(row: &Row<'_>) -> Result<DownloadSessionRecord, DbError> {
    Ok(DownloadSessionRecord {
        id: row::text(row, 0)?,
        owner_type: row::text(row, 1)?,
        owner_id: row::text(row, 2)?,
        status: row::value(row, 3)?,
        total_tasks: row::int(row, 4)?,
        completed_tasks: row::int(row, 5)?,
        total_bytes: row::opt_int(row, 6)?,
        downloaded_bytes: row::int(row, 7)?,
        created_at: row::int(row, 8)?,
        updated_at: row::int(row, 9)?,
        finished_at: row::opt_int(row, 10)?,
    })
}
