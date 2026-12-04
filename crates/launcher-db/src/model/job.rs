//! Maintenance job records: garbage collection and backups share a job state machine.

use super::text_enum;

text_enum! {
    /// Lifecycle shared by GC and backup jobs.
    pub enum JobState {
        /// Waiting for a worker.
        Queued => "queued",
        /// Running.
        Running => "running",
        /// Finished successfully.
        Completed => "completed",
        /// Failed.
        Failed => "failed",
        /// Cancelled by the user.
        Cancelled => "cancelled",
    }
}

text_enum! {
    /// What a garbage collection job is allowed to touch.
    pub enum GcJobKind {
        /// Every category.
        Full => "full",
        /// Unreferenced artifacts only.
        Artifacts => "artifacts",
        /// Unreferenced runtimes only.
        Runtimes => "runtimes",
        /// Expired backups according to retention.
        Backups => "backups",
        /// Expired metadata cache rows and stale downloads.
        Cache => "cache",
    }
}

text_enum! {
    /// What a backup captures.
    pub enum BackupKind {
        /// Instance directory plus manifest.
        Full => "full",
        /// Worlds, configs, mods and user files.
        GameData => "game_data",
        /// `saves/` only.
        Worlds => "worlds",
        /// `config/`, `options.txt` and similar.
        Configs => "configs",
        /// `mods/` only.
        Mods => "mods",
        /// Portable archive with a restore manifest.
        Portable => "portable",
    }
}

/// One garbage collection run, including its dry-run report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcJobRecord {
    /// Opaque job id.
    pub id: String,
    /// Scope of the sweep.
    pub kind: GcJobKind,
    /// Current state.
    pub state: JobState,
    /// When true the job only computes candidates and deletes nothing.
    pub dry_run: bool,
    /// Files must be unreferenced for at least this long before deletion.
    pub grace_seconds: i64,
    /// How many candidates the planner found.
    pub candidate_count: i64,
    /// How many files were actually deleted.
    pub deleted_count: i64,
    /// Bytes reclaimed.
    pub reclaimed_bytes: i64,
    /// Planner/apply report, opaque JSON.
    pub report_json: Option<String>,
    /// Unix seconds when the job was queued.
    pub created_at: i64,
    /// Unix seconds when it started.
    pub started_at: Option<i64>,
    /// Unix seconds when it finished.
    pub finished_at: Option<i64>,
    /// Last failure message.
    pub error: Option<String>,
}

/// One backup run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupJobRecord {
    /// Opaque job id.
    pub id: String,
    /// Instance being backed up; `None` once the instance is deleted.
    pub instance_id: Option<String>,
    /// What the backup captures.
    pub kind: BackupKind,
    /// Current state.
    pub state: JobState,
    /// Absolute archive or directory the backup is written to.
    pub destination: String,
    /// Final size in bytes, when known.
    pub size_bytes: Option<i64>,
    /// Unix seconds when the job was queued.
    pub created_at: i64,
    /// Unix seconds when it started.
    pub started_at: Option<i64>,
    /// Unix seconds when it finished.
    pub finished_at: Option<i64>,
    /// Last failure message.
    pub error: Option<String>,
}
