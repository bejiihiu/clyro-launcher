//! Download queue records: sessions group tasks, tasks carry resumable state.

use super::text_enum;

text_enum! {
    /// Scheduling class. Critical files gate the current install stage.
    pub enum DownloadPriority {
        /// Needed before the next install step can run.
        Critical => "critical",
        /// Regular assets and libraries.
        Normal => "normal",
        /// Optional prefetch.
        Background => "background",
    }
}

text_enum! {
    /// State of a single download task.
    pub enum DownloadState {
        /// Waiting for a worker.
        Queued => "queued",
        /// A worker owns it right now.
        Running => "running",
        /// Paused by the user or by a scheduler decision.
        Paused => "paused",
        /// Finished and verified.
        Completed => "completed",
        /// Failed after its retries.
        Failed => "failed",
        /// Cancelled by the user.
        Cancelled => "cancelled",
    }
}

text_enum! {
    /// State of a download session (the aggregate shown in the UI).
    pub enum DownloadSessionState {
        /// At least one task is still pending.
        Running => "running",
        /// Every task finished.
        Completed => "completed",
        /// A task failed and the session stopped.
        Failed => "failed",
        /// Cancelled by the user.
        Cancelled => "cancelled",
    }
}

/// One downloadable file. `destination` is unique: the manager dedupes by target path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadTaskRecord {
    /// Opaque task id.
    pub id: String,
    /// Session that owns the task, if it was created by one.
    pub session_id: Option<String>,
    /// Source URL.
    pub url: String,
    /// Final absolute destination path.
    pub destination: String,
    /// Expected size, when the metadata provides it.
    pub expected_size: Option<i64>,
    /// Expected SHA-1, when the metadata provides it.
    pub expected_sha1: Option<String>,
    /// Expected SHA-256, when the metadata provides it.
    pub expected_sha256: Option<String>,
    /// Scheduling class.
    pub priority: DownloadPriority,
    /// Current state.
    pub state: DownloadState,
    /// Bytes already on disk (resume offset).
    pub downloaded_bytes: i64,
    /// How many attempts have started.
    pub attempts: i64,
    /// Unix seconds when the task was enqueued.
    pub created_at: i64,
    /// Unix seconds of the last update.
    pub updated_at: i64,
    /// Unix seconds when the first attempt started.
    pub started_at: Option<i64>,
    /// Unix seconds when the transfer completed.
    pub completed_at: Option<i64>,
    /// Last failure message, cleared when a retry starts.
    pub last_error: Option<String>,
}

/// A group of tasks belonging to one operation (an install, a pack update, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSessionRecord {
    /// Opaque session id.
    pub id: String,
    /// Owner namespace, e.g. `installation`.
    pub owner_type: String,
    /// Owner id.
    pub owner_id: String,
    /// Aggregate state.
    pub status: DownloadSessionState,
    /// Task count, refreshed from the task table.
    pub total_tasks: i64,
    /// Completed task count, refreshed from the task table.
    pub completed_tasks: i64,
    /// Sum of expected sizes, when known.
    pub total_bytes: Option<i64>,
    /// Sum of downloaded bytes.
    pub downloaded_bytes: i64,
    /// Unix seconds when the session was created.
    pub created_at: i64,
    /// Unix seconds of the last update.
    pub updated_at: i64,
    /// Unix seconds when the session finished.
    pub finished_at: Option<i64>,
}
