//! Typed diagnostics failures with the category/recovery metadata the UI and logs use.
//!
//! No variant keeps a secret: transport and URL errors are already scrubbed at their
//! source, and this crate only formats paths that the caller already chose to expose.

use std::io;
use std::path::PathBuf;

use launcher_db::DbError;
use launcher_download::DownloadError;
use launcher_storage::StorageError;
use thiserror::Error;

/// Coarse failure category, stable enough for UI routing and log filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    /// A path, target or bundle request failed validation.
    Validation,
    /// A filesystem read or write failed.
    Filesystem,
    /// Serialization, archive or system-info formatting failed.
    Format,
    /// A bounded diagnostic output would exceed its configured limit.
    Limit,
    /// The database rejected or lost the write.
    Persistence,
    /// The storage engine refused the operation.
    Storage,
    /// The download manager refused or failed a transfer.
    Download,
    /// Logging or the panic hook could not be installed.
    Logging,
    /// The caller cancelled the operation.
    Cancelled,
}

impl ErrorCategory {
    /// Stable text form for logs and UI labels.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Validation => "validation",
            Self::Filesystem => "filesystem",
            Self::Format => "format",
            Self::Limit => "limit",
            Self::Persistence => "persistence",
            Self::Storage => "storage",
            Self::Download => "download",
            Self::Logging => "logging",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What the caller can do about the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Recoverability {
    /// Retry the same call; nothing else needs to change.
    Retryable,
    /// The state can be repaired, but not by repeating the exact call.
    Recoverable,
    /// The user has to change configuration, free space or permissions first.
    RequiresUserAction,
    /// Nothing in this process can fix it.
    Fatal,
}

/// One concrete next step suggested to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SuggestedAction {
    /// Retry after a short delay.
    Retry,
    /// Free disk space or point the output at another path.
    FreeSpace,
    /// Fix the request, configuration or filter string.
    FixRequest,
    /// Run the repair flow again with a fresh scan.
    RepairInstance,
    /// Nothing automatic is possible.
    None,
}

/// Something went wrong in the diagnostics crate.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DiagnosticsError {
    /// A filesystem operation failed.
    #[error("io error at {path}: {source}")]
    Io {
        /// Path involved in the failure.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: io::Error,
    },

    /// A path or request field failed validation.
    #[error("invalid {what}: {reason}")]
    Invalid {
        /// Field that failed validation.
        what: &'static str,
        /// Why it was rejected.
        reason: String,
    },

    /// A bounded diagnostic output would exceed its limit.
    #[error("{what} exceeds the configured limit ({limit})")]
    LimitExceeded {
        /// Artifact or field that overflowed.
        what: &'static str,
        /// Human-readable limit that was hit.
        limit: String,
    },

    /// JSON serialization failed.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// ZIP writing failed.
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),

    /// The storage engine failed.
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    /// The cache facade failed.
    #[error("cache error: {0}")]
    Cache(Box<launcher_cache::CacheError>),

    /// The download manager failed.
    #[error("download error: {0}")]
    Download(#[from] DownloadError),

    /// The database failed.
    #[error("database error: {0}")]
    Database(#[from] DbError),

    /// A shared path, hash or time helper failed.
    #[error("utility error: {0}")]
    Utils(#[from] launcher_utils::UtilsError),

    /// Logging or the panic hook could not be initialized.
    #[error("logging init failed: {reason}")]
    Logging {
        /// Why the subscriber or hook was rejected.
        reason: String,
    },

    /// The caller cancelled the operation.
    #[error("operation cancelled")]
    Cancelled,
}

impl From<launcher_cache::CacheError> for DiagnosticsError {
    fn from(error: launcher_cache::CacheError) -> Self {
        Self::Cache(Box::new(error))
    }
}

impl DiagnosticsError {
    /// Coarse category for UI routing.
    pub const fn category(&self) -> ErrorCategory {
        match self {
            Self::Io { .. } => ErrorCategory::Filesystem,
            Self::Invalid { .. } => ErrorCategory::Validation,
            Self::LimitExceeded { .. } => ErrorCategory::Limit,
            Self::Json(_) | Self::Zip(_) => ErrorCategory::Format,
            Self::Storage(_) | Self::Cache(_) => ErrorCategory::Storage,
            Self::Download(_) => ErrorCategory::Download,
            Self::Database(_) => ErrorCategory::Persistence,
            Self::Utils(_) => ErrorCategory::Validation,
            Self::Logging { .. } => ErrorCategory::Logging,
            Self::Cancelled => ErrorCategory::Cancelled,
        }
    }

    /// Whether a retry can plausibly succeed.
    pub fn recoverability(&self) -> Recoverability {
        match self {
            Self::Io { source, .. } => {
                if launcher_utils::is_transient_io_error(source) {
                    Recoverability::Retryable
                } else {
                    Recoverability::RequiresUserAction
                }
            }
            Self::Invalid { .. } => Recoverability::RequiresUserAction,
            Self::LimitExceeded { .. } => Recoverability::RequiresUserAction,
            Self::Json(_) | Self::Zip(_) => Recoverability::Fatal,
            Self::Storage(_) | Self::Cache(_) => Recoverability::Recoverable,
            Self::Download(_) => Recoverability::Retryable,
            Self::Database(_) => Recoverability::Recoverable,
            Self::Utils(_) => Recoverability::RequiresUserAction,
            Self::Logging { .. } => Recoverability::RequiresUserAction,
            Self::Cancelled => Recoverability::Retryable,
        }
    }

    /// One concrete next step.
    pub const fn suggested_action(&self) -> SuggestedAction {
        match self {
            Self::Io { .. } => SuggestedAction::FreeSpace,
            Self::Invalid { .. } => SuggestedAction::FixRequest,
            Self::LimitExceeded { .. } => SuggestedAction::FixRequest,
            Self::Json(_) | Self::Zip(_) => SuggestedAction::None,
            Self::Storage(_) | Self::Cache(_) | Self::Database(_) => {
                SuggestedAction::RepairInstance
            }
            Self::Utils(_) => SuggestedAction::FixRequest,
            Self::Download(_) | Self::Cancelled => SuggestedAction::Retry,
            Self::Logging { .. } => SuggestedAction::FixRequest,
        }
    }

    /// Build an IO error that keeps the path separate from the OS message.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Build a validation error.
    pub fn invalid(what: &'static str, reason: impl Into<String>) -> Self {
        Self::Invalid {
            what,
            reason: reason.into(),
        }
    }
}
