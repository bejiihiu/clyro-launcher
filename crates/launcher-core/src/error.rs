//! Typed instance errors with the category/context/recovery metadata the UI needs.
//!
//! Every failure carries enough information for the caller to decide whether to
//! retry, ask the user, repair the instance or give up. No `panic!` on expected
//! filesystem, database or validation failures.

use std::io;
use std::path::PathBuf;

use launcher_utils::{OperationId, UtilsError};
use thiserror::Error;

use crate::ids::IdError;
use crate::manifest::ManifestError;
use crate::state::StateTransitionError;

/// Coarse failure category, stable enough for UI routing and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    /// Bad id, name, manifest, state move or path.
    Validation,
    /// The instance (or row) does not exist.
    NotFound,
    /// The id is already taken.
    Conflict,
    /// Another operation holds the instance lock.
    Locked,
    /// The database rejected or lost the write.
    Persistence,
    /// A filesystem operation failed.
    Filesystem,
    /// The on-disk data and the index disagree, or a file is broken.
    Integrity,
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
        }
    }
}

/// What the caller can do about the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Recoverability {
    /// Try the same operation again; nothing else needs to change.
    Retryable,
    /// The state can be recovered, but not by repeating the exact call.
    Recoverable,
    /// The user has to change something first.
    RequiresUserAction,
    /// Nothing in this process can fix it.
    Fatal,
}

/// One concrete next step suggested to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SuggestedAction {
    /// Retry after a short delay.
    Retry,
    /// Wait for the other operation or the game to release the instance.
    WaitForLock,
    /// Pick a different instance id.
    ChooseAnotherId,
    /// Run the repair flow.
    RepairInstance,
    /// Remove and recreate the instance.
    RecreateInstance,
    /// Fix the typed settings and save again.
    FixSettings,
    /// Refresh the list; the row or directory disappeared.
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
            Self::ChooseAnotherId => "choose_another_id",
            Self::RepairInstance => "repair_instance",
            Self::RecreateInstance => "recreate_instance",
            Self::FixSettings => "fix_settings",
            Self::RefreshList => "refresh_list",
            Self::None => "none",
        }
    }
}

/// Where a failure happened. Fields are optional because not every error has
/// an instance or a path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorContext {
    /// Instance id, when the failure belongs to one.
    pub instance: Option<String>,
    /// Operation id, when the caller wrapped the failure.
    pub operation: Option<OperationId>,
    /// Filesystem path involved in the failure.
    pub path: Option<PathBuf>,
}

/// Something went wrong while managing an instance.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum InstanceError {
    /// An id failed validation.
    #[error("invalid identifier: {0}")]
    InvalidId(#[from] IdError),

    /// A display name failed validation.
    #[error("invalid instance name: {0}")]
    InvalidName(String),

    /// The request is internally inconsistent (for example cloning onto itself).
    #[error("invalid instance request: {0}")]
    InvalidRequest(String),

    /// No instance with this id exists.
    #[error("instance `{id}` was not found")]
    NotFound {
        /// Requested id.
        id: String,
    },

    /// The id is already used by another instance.
    #[error("instance `{id}` already exists")]
    AlreadyExists {
        /// Requested id.
        id: String,
    },

    /// Another operation holds the instance lock.
    #[error("instance `{id}` is locked by another operation")]
    Busy {
        /// Requested id.
        id: String,
    },

    /// The manifest is missing, unreadable or invalid.
    #[error("instance `{instance}` manifest error: {source}")]
    Manifest {
        /// Instance id.
        instance: String,
        /// Underlying manifest failure.
        #[source]
        source: ManifestError,
    },

    /// The requested lifecycle move is not allowed.
    #[error("instance `{instance}` lifecycle error: {source}")]
    State {
        /// Instance id.
        instance: String,
        /// Underlying state machine failure.
        #[source]
        source: StateTransitionError,
    },

    /// The database rejected the operation.
    #[error("instance database error: {0}")]
    Database(#[from] launcher_db::DbError),

    /// A filesystem operation failed.
    #[error("instance filesystem error at {path}: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Operating-system error.
        #[source]
        source: io::Error,
    },

    /// A shared utility rejected a path or a lock.
    #[error("instance helper error: {0}")]
    Utils(#[from] UtilsError),

    /// A path the caller supplied is not safe to join onto the instance root.
    #[error("unsafe instance path `{path}`: {reason}")]
    UnsafePath {
        /// Rejected path, rendered lossily.
        path: String,
        /// Why it was rejected.
        reason: String,
    },

    /// Typed instance settings failed validation or parsing.
    #[error("invalid instance settings: {0}")]
    InvalidSettings(String),

    /// The on-disk instance is structurally broken.
    #[error("instance `{instance}` is corrupt: {reason}")]
    Corrupt {
        /// Instance id.
        instance: String,
        /// Human-readable detail.
        reason: String,
    },

    /// A higher-level operation failed; keeps the operation id for the log span.
    #[error("instance operation {operation} failed: {source}")]
    OperationFailed {
        /// Operation that failed.
        operation: OperationId,
        /// Wrapped failure.
        #[source]
        source: Box<InstanceError>,
    },
}

impl InstanceError {
    /// Coarse category for UI routing.
    pub fn category(&self) -> ErrorCategory {
        match self {
            Self::InvalidId(_)
            | Self::InvalidName(_)
            | Self::InvalidRequest(_)
            | Self::UnsafePath { .. }
            | Self::InvalidSettings(_)
            | Self::Manifest { .. }
            | Self::State { .. } => ErrorCategory::Validation,
            Self::NotFound { .. } => ErrorCategory::NotFound,
            Self::AlreadyExists { .. } => ErrorCategory::Conflict,
            Self::Busy { .. } => ErrorCategory::Locked,
            Self::Database(_) => ErrorCategory::Persistence,
            Self::Io { .. } | Self::Utils(_) => ErrorCategory::Filesystem,
            Self::Corrupt { .. } => ErrorCategory::Integrity,
            Self::OperationFailed { source, .. } => source.category(),
        }
    }

    /// Whether the same call can be retried.
    pub fn recoverability(&self) -> Recoverability {
        match self {
            Self::Busy { .. } => Recoverability::Retryable,
            Self::NotFound { .. } | Self::AlreadyExists { .. } => {
                Recoverability::RequiresUserAction
            }
            Self::InvalidId(_)
            | Self::InvalidName(_)
            | Self::InvalidRequest(_)
            | Self::UnsafePath { .. }
            | Self::InvalidSettings(_)
            | Self::State { .. } => Recoverability::RequiresUserAction,
            Self::Manifest { .. } | Self::Corrupt { .. } => Recoverability::Recoverable,
            Self::Database(source) => {
                if source.is_busy() {
                    Recoverability::Retryable
                } else {
                    Recoverability::Fatal
                }
            }
            Self::Io { source, .. } => match source.kind() {
                io::ErrorKind::Interrupted
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut => Recoverability::Retryable,
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
                    Recoverability::Recoverable
                }
                _ => Recoverability::Fatal,
            },
            Self::Utils(source) => match source {
                UtilsError::Lock { .. } | UtilsError::RetryExhausted { .. } => {
                    Recoverability::Retryable
                }
                _ => Recoverability::Fatal,
            },
            Self::OperationFailed { source, .. } => source.recoverability(),
        }
    }

    /// Suggested next action for the caller or the UI.
    pub fn suggested_action(&self) -> SuggestedAction {
        match self {
            Self::Busy { .. } => SuggestedAction::WaitForLock,
            Self::AlreadyExists { .. } => SuggestedAction::ChooseAnotherId,
            Self::NotFound { .. } => SuggestedAction::RefreshList,
            Self::InvalidId(_)
            | Self::InvalidName(_)
            | Self::InvalidRequest(_)
            | Self::UnsafePath { .. }
            | Self::InvalidSettings(_) => SuggestedAction::FixSettings,
            Self::Manifest { .. } | Self::State { .. } | Self::Corrupt { .. } => {
                SuggestedAction::RepairInstance
            }
            Self::Database(source) => {
                if source.is_busy() {
                    SuggestedAction::Retry
                } else {
                    SuggestedAction::None
                }
            }
            Self::Io { source, .. } => match source.kind() {
                io::ErrorKind::Interrupted
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut => SuggestedAction::Retry,
                io::ErrorKind::NotFound => SuggestedAction::RefreshList,
                io::ErrorKind::PermissionDenied => SuggestedAction::FixSettings,
                _ => SuggestedAction::None,
            },
            Self::Utils(UtilsError::Lock { .. }) => SuggestedAction::WaitForLock,
            Self::Utils(UtilsError::RetryExhausted { .. }) => SuggestedAction::Retry,
            Self::Utils(_) => SuggestedAction::None,
            Self::OperationFailed { source, .. } => source.suggested_action(),
        }
    }

    /// Structured context extracted from the variant.
    pub fn context(&self) -> ErrorContext {
        let mut context = ErrorContext::default();
        match self {
            Self::NotFound { id } | Self::AlreadyExists { id } | Self::Busy { id } => {
                context.instance = Some(id.clone())
            }
            Self::Manifest { instance, .. }
            | Self::State { instance, .. }
            | Self::Corrupt { instance, .. } => context.instance = Some(instance.clone()),
            Self::Io { path, .. } => context.path = Some(path.clone()),
            Self::UnsafePath { path, .. } => context.path = Some(PathBuf::from(path)),
            Self::OperationFailed { operation, .. } => context.operation = Some(*operation),
            _ => {}
        }
        context
    }

    /// True when the exact call is expected to succeed later.
    pub fn is_retryable(&self) -> bool {
        self.recoverability() == Recoverability::Retryable
    }

    /// True when the instance can be brought back without deleting it.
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
    fn busy_is_retryable_and_points_at_the_lock() {
        let error = InstanceError::Busy {
            id: "survival".to_owned(),
        };
        assert_eq!(error.category(), ErrorCategory::Locked);
        assert!(error.is_retryable());
        assert_eq!(error.suggested_action(), SuggestedAction::WaitForLock);
        assert_eq!(error.context().instance.as_deref(), Some("survival"));
    }

    #[test]
    fn duplicate_is_a_conflict() {
        let error = InstanceError::AlreadyExists {
            id: "survival".to_owned(),
        };
        assert_eq!(error.category(), ErrorCategory::Conflict);
        assert!(!error.is_retryable());
        assert_eq!(error.suggested_action(), SuggestedAction::ChooseAnotherId);
    }

    #[test]
    fn operation_wrapper_keeps_inner_metadata() {
        let operation = OperationId::new();
        let error = InstanceError::Busy {
            id: "survival".to_owned(),
        }
        .with_operation(operation);

        assert_eq!(error.category(), ErrorCategory::Locked);
        assert_eq!(error.context().operation, Some(operation));
        assert!(error.is_retryable());
    }

    #[test]
    fn io_kinds_map_to_sane_actions() {
        let missing = InstanceError::Io {
            path: PathBuf::from("x"),
            source: io::Error::from(io::ErrorKind::NotFound),
        };
        assert_eq!(missing.suggested_action(), SuggestedAction::RefreshList);
        assert!(missing.is_recoverable());
    }
}
