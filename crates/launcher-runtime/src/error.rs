//! Typed runtime errors.
//!
//! Failures are split by what a caller can do about them: retry a transfer,
//! install a missing runtime, fix a custom path, or stop and report corruption.
//! Messages never contain credentials or full signed URLs.

use std::io;
use std::path::PathBuf;

use launcher_db::DbError;
use launcher_download::DownloadError;
use launcher_storage::StorageError;
use launcher_utils::UtilsError;
use thiserror::Error;

/// Everything the runtime manager can fail with.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// A local filesystem operation failed.
    #[error("i/o error at `{path}`: {source}")]
    Io {
        /// Path involved.
        path: PathBuf,
        /// Operating-system error.
        #[source]
        source: io::Error,
    },

    /// A shared helper rejected an operation.
    #[error(transparent)]
    Utils(#[from] UtilsError),

    /// The storage layout or registry rejected an operation.
    #[error(transparent)]
    Storage(#[from] StorageError),

    /// The database rejected a read or write.
    #[error(transparent)]
    Database(#[from] DbError),

    /// The download manager failed.
    #[error(transparent)]
    Download(#[from] DownloadError),

    /// The temporary-resource cache failed.
    #[error(transparent)]
    Cache(Box<launcher_cache::CacheError>),

    /// An HTTP request failed.
    #[error("could not fetch `{url}`: {message}")]
    Http {
        /// Redacted URL (scheme, host and path only).
        url: String,
        /// Transport or status failure description.
        message: String,
    },

    /// The configured proxy URL was rejected.
    #[error("invalid proxy URL: {reason}")]
    InvalidProxy {
        /// Why it was rejected.
        reason: String,
    },

    /// A JSON document did not match the expected shape.
    #[error("invalid JSON in {context}: {source}")]
    Json {
        /// What was being parsed.
        context: String,
        /// Parser error.
        #[source]
        source: serde_json::Error,
    },

    /// A version string could not be understood.
    #[error("could not parse java version `{value}`")]
    InvalidVersion {
        /// Offending version text.
        value: String,
    },

    /// A directory does not look like a usable Java home.
    #[error("`{path}` is not a usable java runtime: {reason}")]
    InvalidRuntime {
        /// Directory that was inspected.
        path: PathBuf,
        /// Why it was rejected.
        reason: String,
    },

    /// The java launcher exists but is not executable.
    #[error("`{path}` is not executable")]
    NotExecutable {
        /// Binary path.
        path: PathBuf,
    },

    /// The requested OS/architecture combination is not supported.
    #[error("unsupported platform {os}/{arch}")]
    UnsupportedPlatform {
        /// Normalized OS name.
        os: String,
        /// Normalized architecture name.
        arch: String,
    },

    /// Mojang has no runtime component for that major on this platform.
    #[error("no mojang runtime component for java {major} on {platform}")]
    NoManagedComponent {
        /// Platform key in `all.json`.
        platform: String,
        /// Requested Java major.
        major: u32,
    },

    /// A file has the wrong length.
    #[error("size mismatch at `{path}`: expected {expected} bytes, got {actual}")]
    SizeMismatch {
        /// File path.
        path: PathBuf,
        /// Expected size.
        expected: u64,
        /// Actual size.
        actual: u64,
    },

    /// A file has the wrong digest.
    #[error("hash mismatch at `{path}`: expected {expected}, got {actual}")]
    HashMismatch {
        /// File path.
        path: PathBuf,
        /// Expected digest.
        expected: String,
        /// Actual digest.
        actual: String,
    },

    /// The manifest only offers an lzma-compressed body.
    ///
    /// The launcher deliberately ships raw-only installs; Mojang currently
    /// provides `raw` for every file we install. An lzma-only entry is reported
    /// instead of silently skipping a file the JVM needs.
    #[error("manifest entry `{path}` only has an lzma download; raw is required")]
    LzmaOnlyEntry {
        /// Manifest path.
        path: String,
    },

    /// A manifest file entry has no download at all.
    #[error("manifest entry `{path}` has no download")]
    MissingDownload {
        /// Manifest path.
        path: String,
    },

    /// An archive failed validation or extraction.
    #[error("archive at `{path}` is unusable: {reason}")]
    Archive {
        /// Archive path.
        path: PathBuf,
        /// Why it was rejected.
        reason: String,
    },

    /// No installed runtime satisfies the requirement.
    #[error("no compatible java runtime: {reason}")]
    NoCompatibleRuntime {
        /// Explanation with the available majors and the requested platform.
        reason: String,
    },

    /// A runtime is still referenced by an instance or installation.
    #[error("runtime `{id}` is used by {references} reference(s)")]
    RuntimeInUse {
        /// Runtime id.
        id: String,
        /// Number of live references.
        references: i64,
    },

    /// Only launcher-managed runtimes may be deleted.
    #[error("runtime `{id}` cannot be removed: {reason}")]
    NotRemovable {
        /// Runtime id.
        id: String,
        /// Why removal was refused.
        reason: String,
    },

    /// The runtime id is unknown.
    #[error("runtime `{id}` is not registered")]
    RuntimeNotFound {
        /// Runtime id.
        id: String,
    },

    /// Staging or moving a freshly installed runtime failed.
    #[error("staging directory `{path}` failed: {reason}")]
    Staging {
        /// Staging path.
        path: PathBuf,
        /// Failure description.
        reason: String,
    },

    /// The selection policy rejected every candidate.
    #[error("runtime selection failed: {reason}")]
    Selection {
        /// Why nothing was selected.
        reason: String,
    },

    /// A download task ended without producing a verified file.
    #[error("installation failed: {0}")]
    DownloadFailed(String),

    /// A custom runtime id does not satisfy the requirement.
    #[error("custom runtime `{id}` is not usable: {reason}")]
    CustomRuntime {
        /// Requested runtime id.
        id: String,
        /// Why it was rejected.
        reason: String,
    },

    /// The stored vendor has no update path.
    #[error("runtime update from vendor `{vendor}` is not supported")]
    UnsupportedUpdate {
        /// Stored vendor string.
        vendor: String,
    },

    /// A background task failed to join.
    #[error("background task failed: {0}")]
    Join(String),

    /// `runtime.json` next to a managed JRE is unreadable.
    #[error("runtime manifest `{path}` is corrupt: {reason}")]
    CorruptManifest {
        /// Manifest path.
        path: PathBuf,
        /// Failure description.
        reason: String,
    },
}

impl From<launcher_cache::CacheError> for RuntimeError {
    fn from(error: launcher_cache::CacheError) -> Self {
        Self::Cache(Box::new(error))
    }
}

impl RuntimeError {
    /// Build an [`RuntimeError::Io`] with the path attached.
    pub(crate) fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Strip userinfo and query before a URL reaches a log or an error.
    pub(crate) fn redact_url(raw: &str) -> String {
        match url::Url::parse(raw) {
            Ok(url) => {
                let host = url.host_str().unwrap_or("<unknown>");
                match url.port() {
                    Some(port) => format!("{}://{host}:{port}{}", url.scheme(), url.path()),
                    None => format!("{}://{host}{}", url.scheme(), url.path()),
                }
            }
            Err(_) => "<invalid url>".to_owned(),
        }
    }
}
