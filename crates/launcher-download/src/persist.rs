//! Durable mirror of the in-memory queue.
//!
//! The manager owns live state; this module turns it into `download_tasks` rows and
//! back. Only plain task fields are stored (never headers, never response bodies),
//! so a resumed process can continue without keeping any secrets on disk.

use std::path::PathBuf;

use launcher_db::{
    Database, DownloadSessionRecord, DownloadSessionState, DownloadState as DbState,
    DownloadTaskRecord,
};
use launcher_utils::now_unix;

use crate::task::{DownloadError, DownloadPriority, DownloadState, DownloadTask};

/// How many rows startup recovery may pull at once.
pub(crate) const RECOVERY_LIMIT: i64 = 10_000;

/// Durable subset of a live task.
#[derive(Debug, Clone)]
pub(crate) struct PersistState {
    pub(crate) state: DownloadState,
    pub(crate) downloaded_bytes: u64,
    pub(crate) attempts: u32,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) completed_at: Option<i64>,
    pub(crate) last_error: Option<String>,
}

/// Build the row for a task.
pub(crate) fn record_for(
    task: &DownloadTask,
    state: &PersistState,
) -> Result<DownloadTaskRecord, DownloadError> {
    Ok(DownloadTaskRecord {
        id: task.id.clone(),
        session_id: task.session_id.clone(),
        url: task.url.clone(),
        destination: task
            .destination
            .to_str()
            .ok_or_else(|| DownloadError::InvalidDestination {
                path: task.destination.display().to_string(),
                reason: "destination is not valid UTF-8".to_owned(),
            })?
            .to_owned(),
        expected_size: task
            .expected_size
            .map(|size| to_i64(size, "expected size"))
            .transpose()?,
        expected_sha1: task.expected_sha1.clone(),
        expected_sha256: task.expected_sha256.clone(),
        priority: task.priority.to_db(),
        state: state.state.to_db(),
        downloaded_bytes: to_i64(state.downloaded_bytes, "downloaded bytes")?,
        attempts: i64::from(state.attempts),
        created_at: state.created_at,
        updated_at: now_unix(),
        started_at: state.started_at,
        completed_at: state.completed_at,
        last_error: state.last_error.clone(),
    })
}

/// Rebuild a task from a row. Values the DB cannot represent are rejected.
pub(crate) fn task_from_record(record: &DownloadTaskRecord) -> Result<DownloadTask, DownloadError> {
    let expected_size = record
        .expected_size
        .map(|size| {
            u64::try_from(size).map_err(|_| DownloadError::InvalidDestination {
                path: record.destination.clone(),
                reason: "stored size is negative".to_owned(),
            })
        })
        .transpose()?;
    Ok(DownloadTask {
        id: record.id.clone(),
        url: record.url.clone(),
        destination: PathBuf::from(&record.destination),
        expected_size,
        expected_sha1: record.expected_sha1.clone(),
        expected_sha256: record.expected_sha256.clone(),
        priority: DownloadPriority::from_db(record.priority),
        headers: Vec::new(),
        session_id: record.session_id.clone(),
    })
}

/// Persist one task with a full-row upsert.
pub(crate) async fn save(
    db: &Database,
    task: &DownloadTask,
    state: &PersistState,
) -> Result<(), DownloadError> {
    let record = record_for(task, state)?;
    db.download_tasks().upsert(&record).await?;
    Ok(())
}

/// Store just the resume offset.
pub(crate) async fn save_offset(db: &Database, id: &str, offset: u64) -> Result<(), DownloadError> {
    let offset = to_i64(offset, "downloaded bytes")?;
    db.download_tasks()
        .mark_progress(id, offset, now_unix())
        .await?;
    Ok(())
}

/// Rows that were queued, paused or left `running` by a previous process.
pub(crate) async fn load_resumable(
    db: &Database,
    stale_before: i64,
) -> Result<Vec<DownloadTaskRecord>, DownloadError> {
    Ok(db
        .download_tasks()
        .list_resumable(stale_before, RECOVERY_LIMIT)
        .await?)
}

/// Create a session row for an owner.
pub(crate) async fn create_session(
    db: &Database,
    owner_type: &str,
    owner_id: &str,
) -> Result<String, DownloadError> {
    let id = uuid::Uuid::new_v4().to_string();
    let now = now_unix();
    db.download_sessions()
        .insert(&DownloadSessionRecord {
            id: id.clone(),
            owner_type: owner_type.to_owned(),
            owner_id: owner_id.to_owned(),
            status: DownloadSessionState::Running,
            total_tasks: 0,
            completed_tasks: 0,
            total_bytes: None,
            downloaded_bytes: 0,
            created_at: now,
            updated_at: now,
            finished_at: None,
        })
        .await?;
    Ok(id)
}

/// Refresh counters and move a session to its terminal state when the last task ends.
pub(crate) async fn finalize_session(db: &Database, session_id: &str) -> Result<(), DownloadError> {
    let now = now_unix();
    db.download_sessions()
        .refresh_counts(session_id, now)
        .await?;
    let tasks = db.download_tasks().list_by_session(session_id).await?;
    if tasks.is_empty() {
        return Ok(());
    }
    let mut pending = false;
    let mut failed = false;
    let mut cancelled = false;
    for record in &tasks {
        match DownloadState::from_db(record.state) {
            DownloadState::Queued | DownloadState::Active | DownloadState::Paused => pending = true,
            DownloadState::Failed => failed = true,
            DownloadState::Cancelled => cancelled = true,
            DownloadState::Completed | DownloadState::Verifying => {}
        }
    }
    if pending {
        return Ok(());
    }
    let status = if failed {
        DownloadSessionState::Failed
    } else if cancelled {
        DownloadSessionState::Cancelled
    } else {
        DownloadSessionState::Completed
    };
    db.download_sessions()
        .set_status(session_id, status, now)
        .await?;
    Ok(())
}

fn to_i64(value: u64, what: &'static str) -> Result<i64, DownloadError> {
    i64::try_from(value).map_err(|_| DownloadError::InvalidHash {
        field: what,
        reason: "value does not fit in a signed 64-bit database column".to_owned(),
    })
}

/// Map a stored state onto the public state enum (used by recovery).
pub(crate) fn state_from_db(state: DbState) -> DownloadState {
    DownloadState::from_db(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_record() {
        let task = DownloadTask::new("https://example.com/a.jar", "libs/a.jar")
            .with_expected_size(10)
            .with_expected_sha1("da39a3ee5e6b4b0d3255bfef95601890afd80709")
            .with_priority(DownloadPriority::Critical);
        let state = PersistState {
            state: DownloadState::Active,
            downloaded_bytes: 4,
            attempts: 2,
            created_at: 10,
            started_at: Some(11),
            completed_at: None,
            last_error: None,
        };
        let record = record_for(&task, &state).expect("record");
        assert_eq!(record.state, DbState::Running);
        assert_eq!(record.downloaded_bytes, 4);
        assert_eq!(record.attempts, 2);

        let back = task_from_record(&record).expect("task");
        assert_eq!(back.url, task.url);
        assert_eq!(back.destination, task.destination);
        assert_eq!(back.priority, DownloadPriority::Critical);
    }

    #[test]
    fn oversized_values_are_rejected() {
        assert!(to_i64(u64::MAX, "size").is_err());
    }
}
