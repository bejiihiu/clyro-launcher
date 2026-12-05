//! Typed errors for pack installation.
//!
//! The enum keeps the low-level cause (provider, download, storage, database)
//! reachable through `source()` so a caller can branch on the category without
//! parsing a message. Messages never carry tokens, signed query strings or file
//! contents.

use launcher_core::InstanceError;
use launcher_db::DbError;
use launcher_download::DownloadError;
use launcher_install::InstallError;
use launcher_storage::StorageError;
use launcher_utils::UtilsError;
use pack_core::PackError;
use pack_resolver::ProviderError;
use thiserror::Error;

/// Everything that can go wrong while planning or installing a pack.
#[derive(Debug, Error)]
pub enum PackInstallError {
    /// The caller passed options that cannot be honoured.
    #[error("invalid pack install options: {0}")]
    Options(String),

    /// The target instance does not exist.
    #[error("instance `{instance}` was not found")]
    InstanceNotFound {
        /// Requested instance id.
        instance: String,
    },

    /// The instance was created for a different game or loader.
    #[error("instance `{instance}` targets {actual} but the pack needs {expected}")]
    RuntimeMismatch {
        /// Instance id.
        instance: String,
        /// What the instance manifest says.
        actual: String,
        /// What the pack lock says.
        expected: String,
    },

    /// The lock and the manifest disagree, or the lock is invalid.
    #[error("invalid pack lock: {detail}")]
    InvalidLock {
        /// Human detail, never a secret.
        detail: String,
    },

    /// No provider is registered for an artifact source.
    #[error("no content provider `{provider}` is registered for artifact `{artifact}`")]
    MissingProvider {
        /// Artifact id.
        artifact: String,
        /// Provider id the source maps to.
        provider: String,
    },

    /// The provider returned no download URL and no local file.
    #[error("artifact `{artifact}` has neither a download URL nor a local file")]
    MissingSource {
        /// Artifact id.
        artifact: String,
    },

    /// The provider or lock did not supply a hash that can verify the bytes.
    #[error("artifact `{artifact}` has no usable hash: {detail}")]
    MissingHash {
        /// Artifact id.
        artifact: String,
        /// Why the hash set is unusable.
        detail: String,
    },

    /// Two pack entries claim the same destination.
    #[error("target `{target}` is claimed by both `{first}` and `{second}`")]
    TargetCollision {
        /// Instance-relative target.
        target: String,
        /// First owner.
        first: String,
        /// Second owner.
        second: String,
    },

    /// A declared target path is not safe to place inside the game directory.
    #[error("target `{target}` is not a safe instance-relative path: {detail}")]
    InvalidTarget {
        /// Declared target.
        target: String,
        /// Why it was rejected.
        detail: String,
    },

    /// The provider's size or hash disagrees with the lock.
    #[error("artifact `{artifact}` metadata mismatch: {detail}")]
    MetadataMismatch {
        /// Artifact id.
        artifact: String,
        /// Which field disagreed.
        detail: String,
    },

    /// The provider explicitly forbids third-party distribution.
    #[error("distribution of artifact `{artifact}` from `{provider}` is not allowed")]
    DistributionDenied {
        /// Artifact id.
        artifact: String,
        /// Provider id.
        provider: String,
    },

    /// The plan has findings the caller asked to treat as fatal.
    #[error("plan was rejected because it would lose content: {detail}")]
    LossRejected {
        /// First lossy finding.
        detail: String,
    },

    /// There is not enough free space for the plan.
    #[error("not enough free space: need {required} bytes, {available} available")]
    InsufficientDiskSpace {
        /// Estimated bytes.
        required: u64,
        /// Available bytes on the target volume.
        available: u64,
    },

    /// An override directory was not supplied for a scope that has files.
    #[error("override scope `{scope}` has files but no source directory was supplied")]
    MissingOverrideRoot {
        /// Scope name.
        scope: String,
    },

    /// An override file named by the lock does not exist in its source directory.
    #[error("override file `{path}` is missing from scope `{scope}`")]
    MissingOverrideFile {
        /// Scope name.
        scope: String,
        /// File name as written in the lock.
        path: String,
    },

    /// The persisted resume state is missing, unreadable or incompatible.
    #[error("cannot resume pack install: {detail}")]
    ResumeState {
        /// Human detail.
        detail: String,
    },

    /// The user cancelled the operation.
    #[error("pack install was cancelled")]
    Cancelled,

    /// The pack lock failed validation.
    #[error(transparent)]
    Pack(#[from] PackError),

    /// A content provider failed.
    #[error(transparent)]
    Provider(#[from] ProviderError),

    /// The download manager failed.
    #[error(transparent)]
    Download(#[from] DownloadError),

    /// A download ended in a non-completed state.
    #[error("download `{artifact}` ended in state {state}: {detail}")]
    DownloadTaskFailed {
        /// Artifact id.
        artifact: String,
        /// Download state token.
        state: String,
        /// Error detail from the task, never a secret.
        detail: String,
    },

    /// Storage failed.
    #[error(transparent)]
    Storage(#[from] StorageError),

    /// The database failed.
    #[error(transparent)]
    Database(#[from] DbError),

    /// The instance manager failed.
    #[error(transparent)]
    Instance(#[from] InstanceError),

    /// The launcher install engine failed.
    #[error(transparent)]
    Install(#[from] InstallError),

    /// A shared utility failed.
    #[error(transparent)]
    Utils(#[from] UtilsError),

    /// JSON encoding or decoding failed.
    #[error("pack install json error: {0}")]
    Json(#[from] serde_json::Error),

    /// A filesystem operation failed.
    #[error("pack install io error at `{path}`: {source}")]
    Io {
        /// Path involved.
        path: String,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
}

impl PackInstallError {
    /// Build an I/O error with the path attached.
    pub(crate) fn io(path: impl AsRef<std::path::Path>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.as_ref().display().to_string(),
            source,
        }
    }

    /// True when the error is a cooperative cancellation, not a failure.
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl From<std::io::Error> for PackInstallError {
    fn from(source: std::io::Error) -> Self {
        Self::Io {
            path: "<unknown>".to_owned(),
            source,
        }
    }
}
