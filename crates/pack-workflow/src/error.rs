//! Typed failures for the workflow layer.
//!
//! The workflow crate composes imports, providers, installs and sync, so its
//! error needs to say *which seam* failed without flattening the underlying
//! taxonomy into strings. Internal seams are wrapped with `#[from]`; external
//! boundaries that only expose a display message are wrapped as `Boundary` so a
//! caller can still tell them apart from a filesystem error.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Something a pack workflow could not do.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WorkflowError {
    /// Two or more format probes were equally confident.
    #[error("format detection is ambiguous: {}", candidates.join(", "))]
    AmbiguousFormat {
        /// Format tokens that tied for the top score.
        candidates: Vec<String>,
    },

    /// No probe reached the confidence floor.
    #[error("no known pack format matched the input: {detail}")]
    UnrecognizedFormat {
        /// Short summary of what the probes said.
        detail: String,
    },

    /// The requested format has no registered importer or exporter.
    #[error("format `{format}` is not registered")]
    UnregisteredFormat {
        /// Format token.
        format: String,
    },

    /// An import needs a directory it may extract into.
    #[error("importing `{path}` needs a staging directory")]
    StagingRequired {
        /// Input path or label.
        path: PathBuf,
    },

    /// The instance has no modpack link, so there is nothing to update.
    #[error("instance `{instance}` is not linked to a modpack")]
    MissingPackLink {
        /// Instance id.
        instance: String,
    },

    /// The installed pack record is missing or unreadable.
    #[error("instance `{instance}` has no installed pack state at `{path}`")]
    MissingInstalledState {
        /// Instance id.
        instance: String,
        /// Expected state file.
        path: PathBuf,
    },

    /// A published release is a draft and cannot drive an update.
    #[error("release `{pack}` {version} is a draft lock; updates need a final lock")]
    DraftRelease {
        /// Pack id.
        pack: String,
        /// Pack version.
        version: String,
    },

    /// The remote lock belongs to another pack than the installed one.
    #[error("remote pack `{actual}` does not match the linked pack `{expected}`")]
    PackMismatch {
        /// Pack the instance follows.
        expected: String,
        /// Pack the remote document describes.
        actual: String,
    },

    /// The remote manifest and lock disagree about identity or version.
    #[error("remote documents are inconsistent: {detail}")]
    InconsistentRemote {
        /// What disagreed.
        detail: String,
    },

    /// The remote lock digest does not match its release stamp.
    #[error("remote lock digest `{actual}` does not match the published digest `{expected}`")]
    LockDigestMismatch {
        /// Digest recorded in the release block.
        expected: String,
        /// Digest computed from the document.
        actual: String,
    },

    /// The target release changes Minecraft or the loader, which needs a
    /// reinstall rather than a file sync.
    #[error("update changes the runtime from {from} to {to}; reinstall the instance")]
    RuntimeChangeRequiresReinstall {
        /// Installed runtime description.
        from: String,
        /// Target runtime description.
        to: String,
    },

    /// A plan still has decisions that have to be made first.
    #[error("the update plan still has {count} unresolved conflict(s)")]
    ConflictsPending {
        /// Number of conflicts.
        count: usize,
    },

    /// The instance changed after the plan was produced.
    #[error("the update plan is stale: {detail}")]
    StalePlan {
        /// What no longer matches.
        detail: String,
    },

    /// There is no previous state to roll back to.
    #[error("instance `{instance}` has no rollback history")]
    NoRollback {
        /// Instance id.
        instance: String,
    },

    /// The caller cancelled the operation.
    #[error("workflow was cancelled")]
    Cancelled,

    /// A path or document failed validation.
    #[error("invalid workflow input: {detail}")]
    InvalidInput {
        /// What was wrong.
        detail: String,
    },

    /// A source URL, Git remote or local path was rejected before acquisition.
    #[error("source rejected: {reason}")]
    SourceRejected {
        /// What policy the source violated.
        reason: String,
    },

    /// A downloaded archive does not match the caller's digest.
    #[error("source archive hash mismatch: expected {expected}, got {actual}")]
    SourceHashMismatch {
        /// Digest the caller supplied.
        expected: String,
        /// Digest computed from the download.
        actual: String,
    },

    /// The downloaded bytes are not a pack archive.
    #[error("source is not a pack archive: {detail}")]
    SourceNotArchive {
        /// What was found instead.
        detail: String,
    },

    /// A Git checkout does not contain a document the import needs.
    #[error("source `{path}` has no {document}")]
    MissingSourceDocument {
        /// Document name (`pack.toml`).
        document: &'static str,
        /// Directory that was checked.
        path: PathBuf,
    },

    /// A source-relative path escaped its root or used a forbidden shape.
    #[error("unsafe source path `{path}`: {detail}")]
    UnsafeSourcePath {
        /// Path as the caller supplied it.
        path: String,
        /// Why it was rejected.
        detail: String,
    },

    /// Required bytes are not available from any local or remote source.
    #[error("missing content for `{path}`: {detail}")]
    MissingContent {
        /// Instance-relative path.
        path: String,
        /// Where the bytes were expected to come from.
        detail: String,
    },

    /// A local file operation failed.
    #[error("i/o error at `{path}`: {source}")]
    Io {
        /// Path being worked on.
        path: PathBuf,
        /// Operating-system error.
        #[source]
        source: io::Error,
    },

    /// JSON parsing or serialization failed.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// The normalized pack model rejected a document.
    #[error(transparent)]
    Pack(#[from] pack_core::PackError),

    /// A format adapter rejected the input.
    #[error(transparent)]
    Format(#[from] pack_format_api::FormatError),

    /// The lock engine rejected a document or failed to write one.
    #[error(transparent)]
    Lock(#[from] pack_lock::LockIoError),

    /// Lock verification found a blocking issue.
    #[error("lock verification failed: {detail}")]
    LockVerify {
        /// First blocking issue.
        detail: String,
    },

    /// The installer rejected the request.
    #[error(transparent)]
    Install(#[from] pack_install::PackInstallError),

    /// The instance layer rejected the request.
    #[error(transparent)]
    Instance(#[from] launcher_core::InstanceError),

    /// A provider rejected a lookup.
    #[error(transparent)]
    Provider(#[from] pack_resolver::ProviderError),

    /// Provider registration failed.
    #[error(transparent)]
    Registry(#[from] pack_resolver::RegistryError),

    /// A repository provider rejected a read.
    #[error(transparent)]
    Repository(#[from] repository_api::RepositoryError),

    /// Local Git rejected a read.
    #[error(transparent)]
    Git(#[from] repository_git::GitError),

    /// The download manager rejected a transfer.
    #[error(transparent)]
    Download(#[from] launcher_download::DownloadError),

    /// Storage or CAS rejected an object.
    #[error(transparent)]
    Storage(#[from] launcher_storage::StorageError),

    /// The database mirror failed.
    #[error(transparent)]
    Database(#[from] launcher_db::DbError),

    /// Sync planning or execution failed.
    #[error(transparent)]
    Sync(#[from] pack_sync::SyncError),

    /// Release diffing failed.
    #[error(transparent)]
    Diff(#[from] pack_diff::DiffError),

    /// A runtime formatting helper failed.
    #[error(transparent)]
    Utils(#[from] launcher_utils::UtilsError),

    /// A generic external boundary failed.
    #[error("{boundary}: {detail}")]
    Boundary {
        /// Name of the seam.
        boundary: &'static str,
        /// Display message from the other crate.
        detail: String,
    },
}

impl WorkflowError {
    /// Short machine code the UI can switch on without parsing `Display`.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::AmbiguousFormat { .. } => "ambiguous_format",
            Self::UnrecognizedFormat { .. } => "unrecognized_format",
            Self::UnregisteredFormat { .. } => "unregistered_format",
            Self::StagingRequired { .. } => "staging_required",
            Self::MissingPackLink { .. } => "missing_pack_link",
            Self::MissingInstalledState { .. } => "missing_installed_state",
            Self::DraftRelease { .. } => "draft_release",
            Self::PackMismatch { .. } => "pack_mismatch",
            Self::InconsistentRemote { .. } => "inconsistent_remote",
            Self::LockDigestMismatch { .. } => "lock_digest_mismatch",
            Self::RuntimeChangeRequiresReinstall { .. } => "runtime_change_requires_reinstall",
            Self::ConflictsPending { .. } => "conflicts_pending",
            Self::StalePlan { .. } => "stale_plan",
            Self::NoRollback { .. } => "no_rollback",
            Self::Cancelled => "cancelled",
            Self::InvalidInput { .. } => "invalid_input",
            Self::SourceRejected { .. } => "source_rejected",
            Self::SourceHashMismatch { .. } => "source_hash_mismatch",
            Self::SourceNotArchive { .. } => "source_not_archive",
            Self::MissingSourceDocument { .. } => "missing_source_document",
            Self::UnsafeSourcePath { .. } => "unsafe_source_path",
            Self::MissingContent { .. } => "missing_content",
            Self::Io { .. } => "io",
            Self::Json(_) => "json",
            Self::Pack(error) => error.code(),
            Self::Format(error) => error.code(),
            Self::Lock(_) => "lock",
            Self::LockVerify { .. } => "lock_verify",
            Self::Install(_) => "install",
            Self::Instance(_) => "instance",
            Self::Provider(_) => "provider",
            Self::Registry(_) => "registry",
            Self::Repository(_) => "repository",
            Self::Git(_) => "git",
            Self::Download(_) => "download",
            Self::Storage(_) => "storage",
            Self::Database(_) => "database",
            Self::Sync(_) => "sync",
            Self::Diff(_) => "diff",
            Self::Utils(_) => "utils",
            Self::Boundary { .. } => "boundary",
        }
    }

    /// True when retrying the same operation can plausibly succeed.
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Download(_) | Self::Repository(_) | Self::Git(_) | Self::Provider(_)
        )
    }

    /// Builds an IO error with the path the operation was working on.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
