//! Typed launch failures.
//!
//! The launch path is the last place a user sees an error before the game
//! window appears, so the category, recoverability and next action have to be
//! unambiguous. Everything here is a value; no `panic!` on a normal filesystem,
//! argument or process failure.

use std::io;
use std::path::PathBuf;

use launcher_runtime::RuntimeError;
use launcher_storage::StorageError;
use thiserror::Error;

/// Coarse class of a launch failure, stable enough for UI routing and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaunchErrorCategory {
    /// The instance, manifest or plan is not launchable.
    Validation,
    /// Authentication material is missing or malformed.
    Auth,
    /// Argument templates or user-supplied arguments are invalid.
    Arguments,
    /// Classpath assembly failed.
    Classpath,
    /// Native extraction or the native directory failed.
    Natives,
    /// The selected Java runtime does not satisfy the instance.
    Runtime,
    /// The operating system refused to start or signal the process.
    Process,
    /// A filesystem read or write failed.
    Filesystem,
    /// The operation was cancelled.
    Cancelled,
    /// A bug or an invariant that should not happen.
    Internal,
}

impl LaunchErrorCategory {
    /// Stable text form for events and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Validation => "validation",
            Self::Auth => "auth",
            Self::Arguments => "arguments",
            Self::Classpath => "classpath",
            Self::Natives => "natives",
            Self::Runtime => "runtime",
            Self::Process => "process",
            Self::Filesystem => "filesystem",
            Self::Cancelled => "cancelled",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for LaunchErrorCategory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// What the caller can do about the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Recoverability {
    /// Try the same launch again; nothing else needs to change.
    Retryable,
    /// The state can be recovered, but not by repeating the exact call.
    Recoverable,
    /// The user has to change something first.
    RequiresUserAction,
    /// Nothing in this process can fix it.
    Fatal,
}

impl Recoverability {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::Recoverable => "recoverable",
            Self::RequiresUserAction => "requires_user_action",
            Self::Fatal => "fatal",
        }
    }
}

/// One concrete next step suggested to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SuggestedAction {
    /// Retry after a short delay.
    Retry,
    /// Launch the instance again.
    LaunchAgain,
    /// Reinstall or repair the instance first.
    RepairInstance,
    /// Pick a different Java runtime.
    ChooseRuntime,
    /// Fix the typed settings and save again.
    FixSettings,
    /// Stop the process and wait for it to exit.
    StopProcess,
    /// No automatic action is possible.
    None,
}

impl SuggestedAction {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::LaunchAgain => "launch_again",
            Self::RepairInstance => "repair_instance",
            Self::ChooseRuntime => "choose_runtime",
            Self::FixSettings => "fix_settings",
            Self::StopProcess => "stop_process",
            Self::None => "none",
        }
    }
}

/// A failed launch attempt.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum LaunchError {
    /// The instance is not in the ready state.
    #[error("instance is not ready to launch (state: {state})")]
    NotReady {
        /// Lifecycle state found in the manifest.
        state: String,
    },

    /// A required file or directory is missing.
    #[error("required launch path is missing: {path}")]
    MissingFile {
        /// Absolute path that was checked.
        path: PathBuf,
    },

    /// A path argument was relative where an absolute one is required.
    #[error("`{field}` must be an absolute path, got `{path}`")]
    NotAbsolute {
        /// Name of the field.
        field: &'static str,
        /// Value that was supplied.
        path: String,
    },

    /// A field carries an invalid value.
    #[error("launch field `{field}` is invalid: {reason}")]
    InvalidField {
        /// Field path.
        field: &'static str,
        /// Human-readable reason.
        reason: String,
    },

    /// A user-supplied JVM argument was rejected.
    #[error("JVM argument {index} is invalid: {reason}")]
    InvalidUserArgument {
        /// Zero-based position in the user argument list.
        index: usize,
        /// Human-readable reason.
        reason: String,
    },

    /// A user-supplied JVM argument tries to move the native path.
    #[error("JVM argument {index} may not override `-Djava.library.path`")]
    ForbiddenUserArgument {
        /// Zero-based position in the user argument list.
        index: usize,
    },

    /// A quoted legacy argument was not closed.
    #[error("legacy argument string has an unclosed quote at character {position}")]
    UnbalancedQuote {
        /// Character offset where the parser stopped.
        position: usize,
    },

    /// The selected runtime is older than the instance needs.
    #[error("Java {found} is too old for this instance; Java {required}+ is required")]
    RuntimeTooOld {
        /// Major version the instance and loader need.
        required: u32,
        /// Major version of the selected runtime.
        found: u32,
    },

    /// Dependency resolution left a blocking conflict.
    #[error("cannot launch: dependency resolution found {count} blocking conflict(s)")]
    BlockingConflict {
        /// Number of blocking conflicts.
        count: usize,
    },

    /// Two JVM arguments disagree about the native directory.
    #[error("`-Djava.library.path` points outside the per-launch native directory: {value}")]
    UnsafeLibraryPath {
        /// The offending value.
        value: String,
    },

    /// A classpath entry cannot be represented on this platform.
    #[error("classpath entry cannot be represented: {path}")]
    InvalidClasspathEntry {
        /// Why the entry was rejected.
        path: String,
    },

    /// Storage failed while preparing natives or reading a file.
    #[error(transparent)]
    Storage(Box<StorageError>),

    /// The runtime crate rejected the Java home or executable.
    #[error(transparent)]
    Runtime(Box<RuntimeError>),

    /// A filesystem operation failed.
    #[error("filesystem error at `{path}`: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },

    /// The operating system refused to start the process.
    #[error("could not start `{program}`: {source}")]
    Spawn {
        /// Program that was about to run.
        program: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },

    /// No process is registered under this id.
    #[error("no launch process registered as `{id}`")]
    ProcessNotFound {
        /// Requested id.
        id: String,
    },

    /// The operating system refused to signal the process.
    #[error("could not signal process {pid}: {reason}")]
    ProcessSignal {
        /// OS process id.
        pid: u32,
        /// Human-readable reason.
        reason: String,
    },

    /// A background task ended unexpectedly.
    #[error("launch task failed: {reason}")]
    Internal {
        /// Human-readable reason.
        reason: String,
    },

    /// The caller cancelled the launch.
    #[error("launch was cancelled")]
    Cancelled,
}

impl LaunchError {
    /// Coarse category of this failure.
    pub fn category(&self) -> LaunchErrorCategory {
        match self {
            Self::NotReady { .. }
            | Self::MissingFile { .. }
            | Self::NotAbsolute { .. }
            | Self::InvalidField { .. } => LaunchErrorCategory::Validation,
            Self::InvalidUserArgument { .. }
            | Self::ForbiddenUserArgument { .. }
            | Self::UnbalancedQuote { .. } => LaunchErrorCategory::Arguments,
            Self::RuntimeTooOld { .. } | Self::Runtime(_) => LaunchErrorCategory::Runtime,
            Self::BlockingConflict { .. } | Self::InvalidClasspathEntry { .. } => {
                LaunchErrorCategory::Classpath
            }
            Self::UnsafeLibraryPath { .. } | Self::Storage(_) => LaunchErrorCategory::Natives,
            Self::Io { .. } => LaunchErrorCategory::Filesystem,
            Self::Spawn { .. } | Self::ProcessNotFound { .. } | Self::ProcessSignal { .. } => {
                LaunchErrorCategory::Process
            }
            Self::Internal { .. } => LaunchErrorCategory::Internal,
            Self::Cancelled => LaunchErrorCategory::Cancelled,
        }
    }

    /// Whether the same call has a real chance to succeed later.
    pub fn is_recoverable(&self) -> bool {
        matches!(
            self.recoverability(),
            Recoverability::Retryable | Recoverability::Recoverable
        )
    }

    /// Full recoverability verdict.
    pub fn recoverability(&self) -> Recoverability {
        match self {
            Self::Cancelled => Recoverability::RequiresUserAction,
            Self::NotReady { .. }
            | Self::MissingFile { .. }
            | Self::RuntimeTooOld { .. }
            | Self::BlockingConflict { .. }
            | Self::InvalidField { .. }
            | Self::NotAbsolute { .. }
            | Self::InvalidUserArgument { .. }
            | Self::ForbiddenUserArgument { .. }
            | Self::UnbalancedQuote { .. }
            | Self::UnsafeLibraryPath { .. }
            | Self::InvalidClasspathEntry { .. } => Recoverability::RequiresUserAction,
            Self::Storage(_) | Self::Io { .. } | Self::Runtime(_) => Recoverability::Recoverable,
            Self::Spawn { .. } | Self::ProcessSignal { .. } => Recoverability::Retryable,
            Self::ProcessNotFound { .. } => Recoverability::Fatal,
            Self::Internal { .. } => Recoverability::Fatal,
        }
    }

    /// Most useful next step for the caller.
    pub fn suggested_action(&self) -> SuggestedAction {
        match self {
            Self::NotReady { .. } | Self::MissingFile { .. } | Self::BlockingConflict { .. } => {
                SuggestedAction::RepairInstance
            }
            Self::RuntimeTooOld { .. } | Self::Runtime(_) => SuggestedAction::ChooseRuntime,
            Self::InvalidField { .. }
            | Self::NotAbsolute { .. }
            | Self::InvalidUserArgument { .. }
            | Self::ForbiddenUserArgument { .. }
            | Self::UnbalancedQuote { .. }
            | Self::UnsafeLibraryPath { .. }
            | Self::InvalidClasspathEntry { .. } => SuggestedAction::FixSettings,
            Self::Storage(_) | Self::Io { .. } | Self::Spawn { .. } => SuggestedAction::Retry,
            Self::ProcessSignal { .. } | Self::ProcessNotFound { .. } => {
                SuggestedAction::StopProcess
            }
            Self::Cancelled => SuggestedAction::LaunchAgain,
            Self::Internal { .. } => SuggestedAction::None,
        }
    }

    /// Build a validation error for one field.
    pub fn invalid_field(field: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidField {
            field,
            reason: reason.into(),
        }
    }

    /// Build an I/O error with its path.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

impl From<StorageError> for LaunchError {
    fn from(error: StorageError) -> Self {
        Self::Storage(Box::new(error))
    }
}

impl From<RuntimeError> for LaunchError {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(Box::new(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_and_recovery_are_stable() {
        let error = LaunchError::NotReady {
            state: "created".to_owned(),
        };
        assert_eq!(error.category(), LaunchErrorCategory::Validation);
        assert!(!error.is_recoverable());
        assert_eq!(error.suggested_action(), SuggestedAction::RepairInstance);

        let error = LaunchError::RuntimeTooOld {
            required: 21,
            found: 17,
        };
        assert_eq!(error.category(), LaunchErrorCategory::Runtime);
        assert_eq!(error.suggested_action(), SuggestedAction::ChooseRuntime);

        let error = LaunchError::Spawn {
            program: PathBuf::from("java"),
            source: io::Error::new(io::ErrorKind::NotFound, "missing"),
        };
        assert!(error.is_recoverable());
        assert_eq!(error.category(), LaunchErrorCategory::Process);
    }

    #[test]
    fn display_never_contains_a_secret() {
        let error = LaunchError::invalid_field("auth.accessToken", "must not be empty");
        let text = error.to_string();
        assert!(text.contains("auth.accessToken"));
        assert!(!text.contains("token="));
    }
}
