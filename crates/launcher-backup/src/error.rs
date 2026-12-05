//! Typed failures for backup, restore, export and import.
//!
//! Every variant carries the path, entry or backup id it is about: a backup
//! failure without its archive path is almost impossible to diagnose from a log.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, BackupError>;

/// Something went wrong while backing up, restoring, exporting or importing.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BackupError {
    /// Filesystem operation failed.
    #[error("i/o error at {path}: {source}")]
    Io {
        /// Location of the failing operation.
        path: PathBuf,
        /// Underlying operating-system error.
        #[source]
        source: io::Error,
    },

    /// Shared utility rejected an input.
    #[error(transparent)]
    Utils(#[from] launcher_utils::UtilsError),

    /// Instance manifest failed validation.
    #[error(transparent)]
    Manifest(#[from] launcher_core::ManifestError),

    /// Instance identifier failed validation.
    #[error(transparent)]
    Id(#[from] launcher_core::IdError),

    /// Loader identifier failed validation.
    #[error(transparent)]
    LoaderId(#[from] launcher_core::LoaderIdError),

    /// Storage manager failed.
    #[error(transparent)]
    Storage(#[from] launcher_storage::StorageError),

    /// Database operation failed.
    #[error(transparent)]
    Db(#[from] launcher_db::DbError),

    /// ZIP reader or writer failed.
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),

    /// JSON encoding or decoding failed.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// A scope glob could not be compiled.
    #[error("invalid backup pattern `{pattern}`: {reason}")]
    InvalidPattern {
        /// Pattern as supplied by the caller.
        pattern: String,
        /// Why the glob parser rejected it.
        reason: String,
    },

    /// The archive does not have the documented shape.
    #[error("invalid backup archive: {reason}")]
    InvalidArchive {
        /// Human-readable reason.
        reason: String,
    },

    /// A required metadata member is missing from the archive.
    #[error("archive is missing `{file}`")]
    MissingMember {
        /// Required member name.
        file: &'static str,
    },

    /// A member name was rejected by the path gate.
    #[error("archive entry `{entry}` is unsafe: {reason}")]
    UnsafeEntry {
        /// Entry name as stored in the archive.
        entry: String,
        /// Why it was rejected.
        reason: String,
    },

    /// A member is a symlink, which this format never ships.
    #[error("archive entry `{entry}` is a symlink; symlinks are not allowed")]
    Symlink {
        /// Entry name.
        entry: String,
    },

    /// A member is encrypted, which this format never ships.
    #[error("archive entry `{entry}` is encrypted; encrypted entries are not allowed")]
    Encrypted {
        /// Entry name.
        entry: String,
    },

    /// The member uses a compression method this build cannot read.
    #[error("archive entry `{entry}` uses unsupported compression `{method}`")]
    UnsupportedCompression {
        /// Entry name.
        entry: String,
        /// Method reported by the zip reader.
        method: String,
    },

    /// The archive contains a path that the manifest does not list.
    #[error("archive entry `{entry}` is not listed in the backup manifest")]
    UnexpectedEntry {
        /// Entry name.
        entry: String,
    },

    /// The archive has a member the manifest claims exists but it is missing.
    #[error("archive is missing the manifest entry `{entry}`")]
    MissingEntry {
        /// Entry name.
        entry: String,
    },

    /// A member is larger than the manifest says.
    #[error("archive entry `{entry}` has size {actual}, the manifest says {expected}")]
    SizeMismatch {
        /// Entry name.
        entry: String,
        /// Size recorded in the manifest.
        expected: u64,
        /// Size read from the archive.
        actual: u64,
    },

    /// A member hash does not match the manifest.
    #[error("archive entry `{entry}` has sha256 {actual}, the manifest says {expected}")]
    HashMismatch {
        /// Entry name.
        entry: String,
        /// Digest recorded in the manifest.
        expected: String,
        /// Digest computed from the archive bytes.
        actual: String,
    },

    /// A source file changed between collection and writing.
    #[error("source file `{path}` changed while it was being backed up")]
    SourceChanged {
        /// Instance-relative path.
        path: String,
    },

    /// The archive or manifest was written by a newer build.
    #[error("backup schema {found} is newer than the supported schema {supported}")]
    UnsupportedSchema {
        /// Schema found in the document.
        found: u32,
        /// Highest schema this build understands.
        supported: u32,
    },

    /// A manifest member would collide with the reserved metadata name.
    #[error("`{path}` is reserved for archive metadata")]
    ReservedEntry {
        /// Offending path.
        path: String,
    },

    /// The archive manifest is larger than the accepted ceiling.
    #[error("archive member `{file}` is larger than the {limit}-byte limit")]
    MemberTooLarge {
        /// Member name.
        file: &'static str,
        /// Limit in bytes.
        limit: u64,
    },

    /// A backup id does not exist in `backup_jobs`.
    #[error("backup `{id}` was not found")]
    BackupNotFound {
        /// Backup id.
        id: String,
    },

    /// A backup is currently being restored and must not be deleted.
    #[error("backup `{id}` is being restored")]
    BackupInUse {
        /// Backup id.
        id: String,
    },

    /// The restore target already exists.
    #[error("restore target already exists: {path}")]
    TargetExists {
        /// Target path.
        path: PathBuf,
    },

    /// The source instance manifest is missing where it is required.
    #[error("instance manifest is missing at {path}")]
    MissingInstanceManifest {
        /// Expected path.
        path: PathBuf,
    },

    /// The import source is not one of the supported shapes.
    #[error("unrecognised import source: {path}")]
    UnrecognizedImport {
        /// Source path.
        path: PathBuf,
    },

    /// The operation was cancelled by the caller's observer.
    #[error("operation cancelled")]
    Cancelled,

    /// The caller supplied an export that does not validate.
    #[error("invalid instance export: {reason}")]
    InvalidExport {
        /// Human-readable reason.
        reason: String,
    },

    /// An observer could not be joined back from the blocking pool.
    #[error("backup worker failed: {0}")]
    Worker(String),
}

impl BackupError {
    /// Attach a path to an operating-system error.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Build an invalid-archive error.
    pub fn invalid_archive(reason: impl Into<String>) -> Self {
        Self::InvalidArchive {
            reason: reason.into(),
        }
    }
}
