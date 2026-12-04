//! Installation journal records: the plan head, ordered steps and the transaction row.

use super::text_enum;

text_enum! {
    /// State of one installation attempt.
    pub enum InstallationState {
        /// Executing the plan.
        Running => "running",
        /// Stopped but resumable.
        Paused => "paused",
        /// Staging was committed and the instance is ready.
        Committed => "committed",
        /// Staging was thrown away.
        RolledBack => "rolled_back",
        /// Unrecoverable failure.
        Failed => "failed",
        /// Cancelled by the user; staging cleanup is in progress or done.
        Cancelled => "cancelled",
    }
}

text_enum! {
    /// Kind of work a step performs. Mirrors the install plan vocabulary.
    pub enum InstallationStepKind {
        /// Fetch an artifact.
        Download => "download",
        /// Extract a native or installer archive.
        Extract => "extract",
        /// Apply a loader profile.
        ApplyProfile => "apply_profile",
        /// Run a Forge/NeoForge processor.
        RunProcessor => "run_processor",
        /// Verify an artifact.
        Verify => "verify",
        /// Commit the staged files.
        Commit => "commit",
    }
}

text_enum! {
    /// State of one installation step.
    pub enum InstallationStepState {
        /// Not started.
        Pending => "pending",
        /// In progress.
        Running => "running",
        /// Finished successfully.
        Completed => "completed",
        /// Failed; the installation decides whether to retry.
        Failed => "failed",
        /// Not needed for this plan.
        Skipped => "skipped",
        /// Stopped because the installation was cancelled.
        Cancelled => "cancelled",
    }
}

text_enum! {
    /// State of the staging transaction for one generation.
    pub enum InstallationTransactionState {
        /// Staging exists and has not been committed.
        Open => "open",
        /// Staging was atomically moved into place.
        Committed => "committed",
        /// Staging was deleted.
        RolledBack => "rolled_back",
    }
}

/// One installation attempt for an instance (or an instance-less repair/pack install).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationRecord {
    /// Opaque installation id.
    pub id: String,
    /// Instance being built; `None` while an instance is still being created.
    pub instance_id: Option<String>,
    /// Adapter/plan kind: `vanilla`, `fabric`, `forge`, `pack`, ...
    pub kind: String,
    /// Minecraft version the plan targets.
    pub game_version: String,
    /// Loader id, when the plan uses one.
    pub loader_id: Option<String>,
    /// Loader version, when the plan uses one.
    pub loader_version: Option<String>,
    /// Current state.
    pub state: InstallationState,
    /// Generation this attempt will produce.
    pub generation: i64,
    /// Serializable plan, opaque JSON. Kept so a restart can resume.
    pub plan_json: Option<String>,
    /// Staging directory used by the transaction, if any.
    pub staging_path: Option<String>,
    /// Unix seconds when the attempt was created.
    pub created_at: i64,
    /// Unix seconds of the last update.
    pub updated_at: i64,
    /// Unix seconds when execution started.
    pub started_at: Option<i64>,
    /// Unix seconds when execution finished (successfully or not).
    pub finished_at: Option<i64>,
    /// Last failure message.
    pub error: Option<String>,
}

/// One ordered step of an installation plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationStepRecord {
    /// Opaque step id.
    pub id: String,
    /// Owning installation.
    pub installation_id: String,
    /// Position in the plan; unique per installation.
    pub ordinal: i64,
    /// What the step does.
    pub kind: InstallationStepKind,
    /// Current state.
    pub state: InstallationStepState,
    /// Step-specific data, opaque JSON (artifact id, processor args, ...).
    pub payload_json: Option<String>,
    /// How many times the step has started.
    pub attempts: i64,
    /// Unix seconds when the step row was created.
    pub created_at: i64,
    /// Unix seconds when the step started.
    pub started_at: Option<i64>,
    /// Unix seconds when the step finished.
    pub finished_at: Option<i64>,
    /// Last failure message.
    pub error: Option<String>,
}

/// The staging transaction that protects one generation of an installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationTransactionRecord {
    /// Opaque transaction id.
    pub id: String,
    /// Installation that owns the transaction.
    pub installation_id: String,
    /// Generation being written.
    pub generation: i64,
    /// Current state.
    pub state: InstallationTransactionState,
    /// Path to the recovery journal, if the transaction writes one.
    pub journal_path: Option<String>,
    /// Unix seconds when the transaction opened.
    pub created_at: i64,
    /// Unix seconds when it was committed or rolled back.
    pub finished_at: Option<i64>,
    /// Last failure message.
    pub error: Option<String>,
}
