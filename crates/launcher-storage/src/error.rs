//! Typed storage errors with the category/context/recovery metadata the UI needs.
//!
//! Every failure mode the launcher can act on gets its own variant. Filesystem,
//! database and shared-utility errors keep their source so diagnostics still see
//! the raw message, but the Display text is stable enough to show in a log.

use std::io;
use std::path::PathBuf;

use launcher_db::DbError;
use launcher_utils::{OperationId, UtilsError};
use thiserror::Error;

/// Coarse failure category, stable enough for UI routing and log filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    /// A root, coordinate, hash or reference failed validation.
    Validation,
    /// The requested root, artifact or object does not exist.
    NotFound,
    /// A root id or path is already configured.
    Conflict,
    /// Another operation holds the object or root lock.
    Locked,
    /// The database rejected or lost the write.
    Persistence,
    /// A filesystem operation failed.
    Filesystem,
    /// Stored bytes disagree with their hash, size or reference row.
    Integrity,
    /// The destination volume cannot take the write.
    InsufficientSpace,
    /// The platform or hash algorithm is not supported for this operation.
    Unsupported,
}

impl ErrorCategory {
    /// Stable text form for logs and UI labels.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Validation => "validation",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::Locked => "locked",
            Self::Persistence => "persistence",
            Self::Filesystem => "filesystem",
            Self::Integrity => "integrity",
            Self::InsufficientSpace => "insufficient_space",
            Self::Unsupported => "unsupported",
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
    /// The user has to change the configuration or free space first.
    RequiresUserAction,
    /// Nothing in this process can fix it.
    Fatal,
}

/// One concrete next step suggested to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SuggestedAction {
    /// Retry after a short delay.
    Retry,
    /// Wait for the other operation to release the lock.
    WaitForLock,
    /// Free disk space or point the category at another root.
    FreeSpace,
    /// Add or enable another storage root for the category.
    ChooseAnotherRoot,
    /// Fix the storage configuration and save again.
    FixConfig,
    /// Run the repair flow for the affected instance or artifact.
    RepairInstance,
    /// Refresh the list; the row or file disappeared.
    RefreshList,
    /// No automatic action is possible.
    None,
}

impl SuggestedAction {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::WaitForLock => "wait_for_lock",
            Self::FreeSpace => "free_space",
            Self::ChooseAnotherRoot => "choose_another_root",
            Self::FixConfig => "fix_config",
            Self::RepairInstance => "repair_instance",
            Self::RefreshList => "refresh_list",
            Self::None => "none",
        }
    }
}

/// Where a failure happened. Fields are optional because not every error has a
/// root, an artifact or a path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorContext {
    /// Storage root id involved in the failure.
    pub root: Option<String>,
    /// Artifact id or content hash involved.
    pub artifact: Option<String>,
    /// Filesystem path involved.
    pub path: Option<PathBuf>,
    /// Operation id, when the caller wrapped the failure.
    pub operation: Option<OperationId>,
}

/// Something went wrong in the storage engine.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StorageError {
    /// A storage root definition is invalid.
    #[error("invalid storage root `{root}`: {reason}")]
    InvalidRoot {
        /// Root id or path that failed validation.
        root: String,
        /// Why it was rejected.
        reason: String,
    },

    /// A relative path could not be built safely.
    #[error("unsafe storage path `{path}`: {reason}")]
    InvalidPath {
        /// Offending path, rendered lossily.
        path: String,
        /// Why it was rejected.
        reason: String,
    },

    /// A root id is not configured.
    #[error("storage root `{root}` is not configured")]
    RootNotFound {
        /// Requested root id.
        root: String,
    },

    /// Another process or task holds the resource this operation needs.
    #[error("storage resource `{resource}` is busy: {reason}")]
    Locked {
        /// Lock path, root id or transaction id that is held.
        resource: String,
        /// Why the caller cannot proceed.
        reason: String,
    },

    /// No enabled root serves the requested category.
    #[error("no enabled storage root serves category `{category}`")]
    NoRootForCategory {
        /// Category that could not be resolved.
        category: String,
    },

    /// Every healthy root for the category is too small.
    #[error(
        "not enough space on any `{category}` root: need {required} bytes, best root has {available}"
    )]
    InsufficientSpace {
        /// Category being resolved.
        category: String,
        /// Bytes required by the operation.
        required: u64,
        /// Largest free space seen on a healthy root.
        available: u64,
    },

    /// A configured root exists but cannot be used right now.
    #[error("storage root `{root}` is unavailable: {reason}")]
    RootUnavailable {
        /// Root id.
        root: String,
        /// Why the health probe failed.
        reason: String,
    },

    /// The bytes read from a source did not match the expected digest.
    #[error("hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        /// Expected `algorithm:hex`.
        expected: String,
        /// Digest computed while streaming.
        actual: String,
    },

    /// The bytes read from a source did not match the recorded size.
    #[error("size mismatch: expected {expected} bytes, got {actual}")]
    SizeMismatch {
        /// Size recorded for the object.
        expected: u64,
        /// Bytes actually streamed.
        actual: u64,
    },

    /// No stored object has this hash.
    #[error("no stored object matches `{hash}`")]
    ArtifactNotFound {
        /// Requested `algorithm:hex`.
        hash: String,
    },

    /// No artifact row has this id.
    #[error("artifact `{id}` is not registered")]
    ArtifactNotRegistered {
        /// Requested artifact id.
        id: String,
    },

    /// No runtime row has this id.
    #[error("runtime `{id}` is not registered")]
    RuntimeNotRegistered {
        /// Requested runtime id.
        id: String,
    },

    /// No storage migration audit row has this id.
    #[error("storage migration `{id}` is not recorded")]
    MigrationNotFound {
        /// Requested migration id.
        id: String,
    },

    /// The CAS only knows SHA-1 and SHA-256.
    #[error("hash algorithm `{algorithm}` is not supported by the content store")]
    UnsupportedHashAlgorithm {
        /// Algorithm name from the caller.
        algorithm: String,
    },

    /// A reference tuple is malformed.
    #[error("invalid artifact reference: {reason}")]
    InvalidReference {
        /// Why the reference was rejected.
        reason: String,
    },

    /// The JSON root configuration is missing, broken or from a newer build.
    #[error("storage configuration at {path}: {reason}")]
    Config {
        /// Config file path.
        path: PathBuf,
        /// Human-readable failure detail.
        reason: String,
    },

    /// The database rejected the operation.
    #[error("storage database error: {0}")]
    Database(#[from] DbError),

    /// A filesystem operation failed.
    #[error("storage filesystem error at {path}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Operating-system error.
        #[source]
        source: io::Error,
    },

    /// A shared utility rejected a path, hash or lock.
    #[error("storage helper error: {0}")]
    Utils(#[from] UtilsError),

    /// The stored data is structurally broken.
    #[error("storage corruption at {path}: {reason}")]
    Corrupt {
        /// Path involved.
        path: PathBuf,
        /// Human-readable detail.
        reason: String,
    },

    /// A destination already exists with different contents and overwriting was
    /// not allowed.
    #[error("storage conflict at {path}: {reason}")]
    Conflict {
        /// Path that already exists.
        path: PathBuf,
        /// Why the operation refused to continue.
        reason: String,
    },

    /// An archive could not be opened or contained a rejected entry.
    #[error("invalid archive at {path}: {reason}")]
    Archive {
        /// Archive path.
        path: PathBuf,
        /// Why the archive was rejected.
        reason: String,
    },

    /// The requested operation is not supported on this platform or layout.
    #[error("unsupported storage operation `{operation}`: {reason}")]
    Unsupported {
        /// Operation name.
        operation: String,
        /// Why it cannot run.
        reason: String,
    },

    /// A higher-level operation failed; keeps the operation id for the log span.
    #[error("storage operation {operation} failed: {source}")]
    OperationFailed {
        /// Operation that failed.
        operation: OperationId,
        /// Wrapped failure.
        #[source]
        source: Box<StorageError>,
    },
}

impl StorageError {
    /// Build an [`StorageError::Io`] with the path attached.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Coarse category for UI routing.
    pub fn category(&self) -> ErrorCategory {
        match self {
            Self::InvalidRoot { .. }
            | Self::InvalidPath { .. }
            | Self::InvalidReference { .. }
            | Self::Config { .. } => ErrorCategory::Validation,
            Self::RootNotFound { .. }
            | Self::NoRootForCategory { .. }
            | Self::ArtifactNotFound { .. }
            | Self::ArtifactNotRegistered { .. }
            | Self::RuntimeNotRegistered { .. }
            | Self::MigrationNotFound { .. } => ErrorCategory::NotFound,
            Self::Locked { .. } => ErrorCategory::Locked,
            Self::Conflict { .. } => ErrorCategory::Conflict,
            Self::InsufficientSpace { .. } => ErrorCategory::InsufficientSpace,
            Self::RootUnavailable { .. } => ErrorCategory::Filesystem,
            Self::HashMismatch { .. } | Self::SizeMismatch { .. } | Self::Corrupt { .. } => {
                ErrorCategory::Integrity
            }
            Self::Archive { .. } => ErrorCategory::Integrity,
            Self::UnsupportedHashAlgorithm { .. } | Self::Unsupported { .. } => {
                ErrorCategory::Unsupported
            }
            Self::Database(_) => ErrorCategory::Persistence,
            Self::Io { .. } | Self::Utils(_) => ErrorCategory::Filesystem,
            Self::OperationFailed { source, .. } => source.category(),
        }
    }

    /// Whether the same call can be retried.
    pub fn recoverability(&self) -> Recoverability {
        match self {
            Self::Database(source) => {
                if source.is_busy() {
                    Recoverability::Retryable
                } else {
                    Recoverability::Fatal
                }
            }
            Self::Utils(source) => match source {
                UtilsError::Lock { .. } | UtilsError::RetryExhausted { .. } => {
                    Recoverability::Retryable
                }
                _ => Recoverability::Fatal,
            },
            Self::Io { source, .. } => match source.kind() {
                io::ErrorKind::Interrupted
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut => Recoverability::Retryable,
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
                    Recoverability::Recoverable
                }
                _ => Recoverability::Fatal,
            },
            Self::RootUnavailable { .. } => Recoverability::Recoverable,
            Self::Locked { .. } => Recoverability::Retryable,
            Self::HashMismatch { .. } | Self::SizeMismatch { .. } | Self::Corrupt { .. } => {
                Recoverability::Recoverable
            }
            Self::Conflict { .. } | Self::Archive { .. } => Recoverability::Recoverable,
            Self::InsufficientSpace { .. }
            | Self::NoRootForCategory { .. }
            | Self::RootNotFound { .. } => Recoverability::RequiresUserAction,
            Self::InvalidRoot { .. }
            | Self::InvalidPath { .. }
            | Self::ArtifactNotFound { .. }
            | Self::ArtifactNotRegistered { .. }
            | Self::RuntimeNotRegistered { .. }
            | Self::MigrationNotFound { .. }
            | Self::InvalidReference { .. }
            | Self::Config { .. } => Recoverability::RequiresUserAction,
            Self::UnsupportedHashAlgorithm { .. } | Self::Unsupported { .. } => {
                Recoverability::Fatal
            }
            Self::OperationFailed { source, .. } => source.recoverability(),
        }
    }

    /// Suggested next action for the caller or the UI.
    pub fn suggested_action(&self) -> SuggestedAction {
        match self {
            Self::InsufficientSpace { .. } => SuggestedAction::FreeSpace,
            Self::Locked { .. } => SuggestedAction::WaitForLock,
            Self::NoRootForCategory { .. } => SuggestedAction::ChooseAnotherRoot,
            Self::RootUnavailable { .. } => SuggestedAction::ChooseAnotherRoot,
            Self::RootNotFound { .. }
            | Self::ArtifactNotFound { .. }
            | Self::RuntimeNotRegistered { .. }
            | Self::MigrationNotFound { .. } => SuggestedAction::RefreshList,
            Self::InvalidRoot { .. }
            | Self::InvalidPath { .. }
            | Self::InvalidReference { .. }
            | Self::Config { .. }
            | Self::ArtifactNotRegistered { .. } => SuggestedAction::FixConfig,
            Self::HashMismatch { .. } | Self::SizeMismatch { .. } | Self::Corrupt { .. } => {
                SuggestedAction::RepairInstance
            }
            Self::Conflict { .. } | Self::Archive { .. } => SuggestedAction::RepairInstance,
            Self::Database(source) => {
                if source.is_busy() {
                    SuggestedAction::Retry
                } else {
                    SuggestedAction::None
                }
            }
            Self::Utils(UtilsError::Lock { .. }) => SuggestedAction::WaitForLock,
            Self::Utils(UtilsError::RetryExhausted { .. }) => SuggestedAction::Retry,
            Self::Utils(_) => SuggestedAction::None,
            Self::Io { source, .. } => match source.kind() {
                io::ErrorKind::Interrupted
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut => SuggestedAction::Retry,
                io::ErrorKind::NotFound => SuggestedAction::RefreshList,
                io::ErrorKind::PermissionDenied => SuggestedAction::FixConfig,
                _ => SuggestedAction::None,
            },
            Self::UnsupportedHashAlgorithm { .. } | Self::Unsupported { .. } => {
                SuggestedAction::None
            }
            Self::OperationFailed { source, .. } => source.suggested_action(),
        }
    }

    /// Structured context extracted from the variant.
    pub fn context(&self) -> ErrorContext {
        let mut context = ErrorContext::default();
        match self {
            Self::InvalidRoot { root, .. }
            | Self::RootNotFound { root }
            | Self::RootUnavailable { root, .. } => context.root = Some(root.clone()),
            Self::NoRootForCategory { category } | Self::InsufficientSpace { category, .. } => {
                context.root = Some(category.clone());
            }
            Self::ArtifactNotFound { hash } | Self::HashMismatch { actual: hash, .. } => {
                context.artifact = Some(hash.clone());
            }
            Self::ArtifactNotRegistered { id } | Self::RuntimeNotRegistered { id } => {
                context.artifact = Some(id.clone());
            }
            Self::InvalidPath { path, .. } => context.path = Some(PathBuf::from(path)),
            Self::Config { path, .. }
            | Self::Io { path, .. }
            | Self::Corrupt { path, .. }
            | Self::Conflict { path, .. }
            | Self::Archive { path, .. } => {
                context.path = Some(path.clone());
            }
            Self::OperationFailed { operation, .. } => context.operation = Some(*operation),
            _ => {}
        }
        context
    }

    /// True when the exact call is expected to succeed later.
    pub fn is_retryable(&self) -> bool {
        self.recoverability() == Recoverability::Retryable
    }

    /// True when the state can be brought back without deleting it.
    pub fn is_recoverable(&self) -> bool {
        matches!(
            self.recoverability(),
            Recoverability::Retryable | Recoverability::Recoverable
        )
    }

    /// Attach an operation id without losing the original error.
    pub fn with_operation(self, operation: OperationId) -> Self {
        match self {
            Self::OperationFailed { .. } => self,
            other => Self::OperationFailed {
                operation,
                source: Box::new(other),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insufficient_space_points_at_the_free_space_action() {
        let error = StorageError::InsufficientSpace {
            category: "objects".to_owned(),
            required: 10,
            available: 4,
        };
        assert_eq!(error.category(), ErrorCategory::InsufficientSpace);
        assert!(!error.is_retryable());
        assert_eq!(error.suggested_action(), SuggestedAction::FreeSpace);
    }

    #[test]
    fn mismatch_is_integrity_and_repairable() {
        let error = StorageError::HashMismatch {
            expected: "sha256:aa".to_owned(),
            actual: "sha256:bb".to_owned(),
        };
        assert_eq!(error.category(), ErrorCategory::Integrity);
        assert_eq!(error.suggested_action(), SuggestedAction::RepairInstance);
    }

    #[test]
    fn io_kinds_map_to_sane_actions() {
        let missing = StorageError::io("x", io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(missing.suggested_action(), SuggestedAction::RefreshList);
        assert!(missing.is_recoverable());

        let denied = StorageError::io("x", io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(denied.suggested_action(), SuggestedAction::FixConfig);
    }

    #[test]
    fn operation_wrapper_keeps_inner_metadata() {
        let operation = OperationId::new();
        let error = StorageError::RootNotFound {
            root: "secondary".to_owned(),
        }
        .with_operation(operation);

        assert_eq!(error.category(), ErrorCategory::NotFound);
        assert_eq!(error.context().operation, Some(operation));
    }
}
