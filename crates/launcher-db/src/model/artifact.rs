//! Content-addressed storage records: artifacts, references, verification history and roots.

use super::text_enum;

text_enum! {
    /// Result of the last size/hash check for an artifact or runtime.
    pub enum VerificationStatus {
        /// Not checked yet.
        Pending => "pending",
        /// Size and hash matched.
        Verified => "verified",
        /// Hash or size did not match.
        Mismatch => "mismatch",
        /// The file disappeared from storage.
        Missing => "missing",
    }
}

text_enum! {
    /// Logical storage category. One physical root serves exactly one category.
    pub enum StorageCategory {
        /// Instance directories.
        Instances => "instances",
        /// Content-addressed immutable objects.
        Objects => "objects",
        /// Minecraft asset objects and indexes.
        Assets => "assets",
        /// Maven libraries.
        Libraries => "libraries",
        /// Version JSON and client jars.
        Versions => "versions",
        /// Java runtimes.
        Runtimes => "runtimes",
        /// Extracted native libraries.
        Natives => "natives",
        /// Cached metadata responses.
        Metadata => "metadata",
        /// Loader installers kept for repair.
        Installers => "installers",
        /// Unfinished downloads.
        Downloads => "downloads",
        /// Backups.
        Backups => "backups",
        /// Generic cache.
        Cache => "cache",
    }
}

text_enum! {
    /// Lifecycle of a storage relocation between two roots.
    pub enum StorageMigrationState {
        /// Planned but not started.
        Pending => "pending",
        /// Copying files and rewriting references.
        Running => "running",
        /// Files moved, references rewritten, old root emptied.
        Completed => "completed",
        /// Failed; the old root is still authoritative.
        Failed => "failed",
        /// Aborted and the incomplete target cleaned up.
        RolledBack => "rolled_back",
    }
}

/// One immutable file registered in shared storage.
///
/// Identity is `(hash_algorithm, hash)`, not the hash alone: Mojang still publishes SHA-1
/// while internal objects are SHA-256, and both may describe the same bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRecord {
    /// Opaque artifact id.
    pub id: String,
    /// `sha1`, `sha256`, `sha512` or `md5`, matching the hash text.
    pub hash_algorithm: String,
    /// Hex digest, lower-case.
    pub hash: String,
    /// Size in bytes.
    pub size: i64,
    /// Root the file lives under; `None` when the path is absolute.
    pub storage_root_id: Option<String>,
    /// Path relative to the root (or absolute when the root is unset).
    pub storage_path: String,
    /// Result of the last verification.
    pub verification_status: VerificationStatus,
    /// Unix seconds of the last successful verification.
    pub verified_at: Option<i64>,
    /// Unix seconds when the row was created.
    pub created_at: i64,
    /// Unix seconds of the last read/link, used by retention policies.
    pub last_accessed_at: Option<i64>,
}

/// A reference from some owner (instance, runtime, pack install, ...) to an artifact.
///
/// References are what keeps the garbage collector from deleting shared files. The tuple
/// `(artifact_id, owner_type, owner_id, purpose)` is unique, so adding twice is a no-op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactReferenceRecord {
    /// Opaque reference id.
    pub id: String,
    /// Referenced artifact.
    pub artifact_id: String,
    /// Owner namespace, e.g. `instance`, `installation`, `pack_install`.
    pub owner_type: String,
    /// Owner id inside that namespace.
    pub owner_id: String,
    /// Why the owner needs the file, e.g. `library`, `asset`, `client`.
    pub purpose: String,
    /// Unix seconds when the reference was added.
    pub created_at: i64,
}

/// One entry of the verification history for an artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactVerificationRecord {
    /// Opaque verification id.
    pub id: String,
    /// Artifact that was checked.
    pub artifact_id: String,
    /// Algorithm used for the check.
    pub algorithm: String,
    /// Hash the metadata claimed.
    pub expected_hash: String,
    /// Hash actually computed, when the file could be read.
    pub actual_hash: Option<String>,
    /// Whether the size matched.
    pub size_ok: bool,
    /// Outcome of the check.
    pub status: VerificationStatus,
    /// Unix seconds when the check ran.
    pub checked_at: i64,
    /// Failure detail, never a secret.
    pub error: Option<String>,
}

/// A configured physical storage location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageRootRecord {
    /// Opaque root id.
    pub id: String,
    /// User-visible label.
    pub name: String,
    /// Absolute path on disk.
    pub path: String,
    /// Category this root serves.
    pub category: StorageCategory,
    /// Lower values are preferred when several enabled roots serve a category.
    pub priority: i64,
    /// Disabled roots stay in the database but are skipped by the resolver.
    pub enabled: bool,
    /// Unix seconds when the root was added.
    pub created_at: i64,
}

/// A relocation of one category's files from one root to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageMigrationRecord {
    /// Opaque migration id.
    pub id: String,
    /// Root files are moved from.
    pub source_root_id: String,
    /// Root files are moved to.
    pub target_root_id: String,
    /// Current state.
    pub status: StorageMigrationState,
    /// Files moved so far.
    pub moved_files: i64,
    /// Bytes moved so far.
    pub moved_bytes: i64,
    /// Unix seconds when the migration was planned.
    pub created_at: i64,
    /// Unix seconds when work started.
    pub started_at: Option<i64>,
    /// Unix seconds when work finished.
    pub finished_at: Option<i64>,
    /// Last error, if any.
    pub error: Option<String>,
}
