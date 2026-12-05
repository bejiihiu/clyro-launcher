//! Typed errors for the sync engine.
//!
//! Every failure names the path it happened on. The variants are small and
//! matchable; nothing formats a whole snapshot or a file body into a message.

use std::io;
use std::path::PathBuf;

use launcher_utils::UtilsError;
use thiserror::Error;

/// Something the sync engine could not do.
#[derive(Debug, Error)]
pub enum SyncError {
    /// A filesystem operation failed.
    #[error("i/o error at {path}: {source}")]
    Io {
        /// Path the operation was working on.
        path: PathBuf,
        /// Underlying operating-system error.
        #[source]
        source: io::Error,
    },

    /// One of the shared launcher helpers rejected an input.
    #[error("shared helper failed: {source}")]
    Utils {
        /// The original error, which already carries its own path.
        #[from]
        #[source]
        source: UtilsError,
    },

    /// A path coming from a snapshot or a lock is not a safe relative path.
    #[error("invalid instance path `{path}`: {reason}")]
    InvalidPath {
        /// Offending path as text.
        path: String,
        /// Why the path gate rejected it.
        reason: String,
    },

    /// The same path appears twice in one snapshot.
    #[error("path `{path}` appears more than once in the snapshot")]
    DuplicatePath {
        /// Offending path.
        path: String,
    },

    /// A path had bytes that are not valid UTF-8.
    #[error("path `{path}` is not valid UTF-8")]
    NonUnicodePath {
        /// Lossy rendering of the path.
        path: String,
    },

    /// The snapshot would contain more files than the configured bound.
    #[error("snapshot exceeds the {limit} file limit")]
    TooManyFiles {
        /// Maximum number of files.
        limit: usize,
    },

    /// Directory walking went deeper than the configured bound.
    #[error("directory tree is deeper than {limit} levels")]
    MaxDepthReached {
        /// Maximum depth.
        limit: usize,
    },

    /// A single file is larger than the snapshot bound.
    #[error("file `{path}` is {size} bytes, above the {limit} byte limit")]
    FileTooLarge {
        /// Offending path.
        path: String,
        /// Actual size.
        size: u64,
        /// Configured maximum.
        limit: u64,
    },

    /// The whole snapshot is larger than the configured bound.
    #[error("snapshot exceeds the {limit} byte total limit")]
    TotalTooLarge {
        /// Configured maximum.
        limit: u64,
    },

    /// Directory walking failed for one entry.
    #[error("could not walk `{path}`: {message}")]
    Walk {
        /// Entry that failed.
        path: String,
        /// Human readable reason.
        message: String,
    },

    /// A glob pattern in the policy did not compile.
    #[error("invalid glob `{pattern}`: {message}")]
    InvalidGlob {
        /// Pattern as written.
        pattern: String,
        /// Compiler message.
        message: String,
    },

    /// A merge needs three sides and one of them has no available bytes.
    #[error("merge for `{path}` needs {side} content but it is not available")]
    MissingContent {
        /// Path being merged.
        path: String,
        /// Which side is missing (`base`, `local` or `remote`).
        side: &'static str,
    },

    /// A downloaded or staged file does not match the plan.
    #[error("hash mismatch for `{path}`: expected {expected}, got {actual}")]
    HashMismatch {
        /// Path being verified.
        path: String,
        /// Hash recorded in the plan.
        expected: String,
        /// Hash of the bytes that actually arrived.
        actual: String,
    },

    /// A downloaded or staged file has the wrong length.
    #[error("size mismatch for `{path}`: expected {expected} bytes, got {actual}")]
    SizeMismatch {
        /// Path being verified.
        path: String,
        /// Size recorded in the plan.
        expected: u64,
        /// Actual size.
        actual: u64,
    },

    /// The instance changed after the plan was produced.
    #[error("`{path}` changed since the plan was made: {detail}")]
    StalePlan {
        /// Path that no longer matches the plan.
        path: String,
        /// What exactly differs.
        detail: String,
    },

    /// Writing the rollback descriptor or a backup file failed.
    #[error("backup failed for `{path}`: {detail}")]
    Backup {
        /// Path being backed up.
        path: String,
        /// Human readable reason.
        detail: String,
    },

    /// Restoring a rollback entry failed.
    #[error("rollback failed for `{path}`: {detail}")]
    Rollback {
        /// Path being restored.
        path: String,
        /// Human readable reason.
        detail: String,
    },

    /// The executor was cancelled; applied changes were rolled back.
    #[error("sync was cancelled and applied changes were rolled back")]
    Cancelled,

    /// A plan asked for an operation this crate cannot perform.
    #[error("unsupported sync operation: {feature}")]
    Unsupported {
        /// Short description of the missing piece.
        feature: String,
    },

    /// Hashing bytes in memory failed.
    #[error("hashing failed: {source}")]
    Hash {
        /// Underlying I/O error from the streaming hasher.
        #[source]
        source: io::Error,
    },

    /// A lock could not be digested.
    #[error("could not digest the pack lock: {message}")]
    LockDigest {
        /// Human readable reason.
        message: String,
    },
}
