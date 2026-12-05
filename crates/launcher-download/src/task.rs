//! Download tasks, their state machine, progress snapshots and typed errors.
//!
//! A task is a value: the manager owns the live copy, the database owns the durable
//! copy, and both are built from [`DownloadTask`]. The error type is deliberately
//! fine-grained around HTTP status classes so callers can tell a missing file from
//! a rate limit without parsing a string.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use launcher_db::{DbError, DownloadPriority as DbPriority, DownloadState as DbState};
use launcher_storage::StorageError;
use launcher_utils::{ContentHash, HashAlgorithm};
use thiserror::Error;
use url::Url;

/// Opaque task identifier.
pub type TaskId = String;

/// Scheduling class. Lower rank runs first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DownloadPriority {
    /// Needed before the next install step can run.
    Critical,
    /// Regular assets, libraries and game files.
    Normal,
    /// Optional prefetch that may wait forever.
    Background,
}

impl DownloadPriority {
    /// Numeric rank used by the scheduler; zero wins.
    pub const fn rank(self) -> u8 {
        match self {
            Self::Critical => 0,
            Self::Normal => 1,
            Self::Background => 2,
        }
    }

    /// Wire name used by the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::Normal => "normal",
            Self::Background => "background",
        }
    }

    pub(crate) fn from_db(value: DbPriority) -> Self {
        match value {
            DbPriority::Critical => Self::Critical,
            DbPriority::Normal => Self::Normal,
            DbPriority::Background => Self::Background,
        }
    }

    pub(crate) fn to_db(self) -> DbPriority {
        match self {
            Self::Critical => DbPriority::Critical,
            Self::Normal => DbPriority::Normal,
            Self::Background => DbPriority::Background,
        }
    }
}

/// Lifecycle of one download task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DownloadState {
    /// Waiting for a worker.
    Queued,
    /// A transfer is running.
    Active,
    /// Paused by the user; the partial file is kept.
    Paused,
    /// Verified and committed.
    Completed,
    /// Stopped after an unrecoverable (or budget-exhausted) error.
    Failed,
    /// Stopped by the user.
    Cancelled,
    /// Bytes are on disk and the size/digest check is running.
    Verifying,
}

impl DownloadState {
    /// Whether no further transition will happen without an explicit retry.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Whether a transfer currently owns resources for this task.
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active | Self::Verifying)
    }

    /// Wire name used by the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Active => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Verifying => "verifying",
        }
    }

    pub(crate) fn to_db(self) -> DbState {
        match self {
            Self::Queued => DbState::Queued,
            Self::Active | Self::Verifying => DbState::Running,
            Self::Paused => DbState::Paused,
            Self::Completed => DbState::Completed,
            Self::Failed => DbState::Failed,
            Self::Cancelled => DbState::Cancelled,
        }
    }

    pub(crate) fn from_db(value: DbState) -> Self {
        match value {
            DbState::Queued => Self::Queued,
            DbState::Running => Self::Active,
            DbState::Paused => Self::Paused,
            DbState::Completed => Self::Completed,
            DbState::Failed => Self::Failed,
            DbState::Cancelled => Self::Cancelled,
        }
    }
}

/// One downloadable file.
///
/// `id` is opaque; [`DownloadTask::new`] generates one. `headers` are applied to the
/// HTTP request and are *never* written to the database, logs or events. Keep
/// credentials out of the URL as well: only the scheme/host/path are ever rendered
/// in error messages.
#[derive(Clone)]
pub struct DownloadTask {
    /// Opaque task id.
    pub id: TaskId,
    /// Absolute source URL.
    pub url: String,
    /// Final destination path.
    pub destination: PathBuf,
    /// Expected size in bytes, when the metadata provides it.
    pub expected_size: Option<u64>,
    /// Expected SHA-1 hex digest, when the metadata provides it.
    pub expected_sha1: Option<String>,
    /// Expected SHA-256 hex digest, when the metadata provides it.
    pub expected_sha256: Option<String>,
    /// Scheduling class.
    pub priority: DownloadPriority,
    /// Extra request headers. Values never leave the transfer boundary.
    pub headers: Vec<(String, String)>,
    /// Optional owning session id.
    pub session_id: Option<String>,
}

impl DownloadTask {
    /// Build a task with a fresh id and no expectations.
    pub fn new(url: impl Into<String>, destination: impl Into<PathBuf>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            url: url.into(),
            destination: destination.into(),
            expected_size: None,
            expected_sha1: None,
            expected_sha256: None,
            priority: DownloadPriority::Normal,
            headers: Vec::new(),
            session_id: None,
        }
    }

    /// Replace the generated id.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    /// Set the expected size.
    #[must_use]
    pub const fn with_expected_size(mut self, size: u64) -> Self {
        self.expected_size = Some(size);
        self
    }

    /// Set the expected SHA-1 digest.
    #[must_use]
    pub fn with_expected_sha1(mut self, digest: impl Into<String>) -> Self {
        self.expected_sha1 = Some(digest.into());
        self
    }

    /// Set the expected SHA-256 digest.
    #[must_use]
    pub fn with_expected_sha256(mut self, digest: impl Into<String>) -> Self {
        self.expected_sha256 = Some(digest.into());
        self
    }

    /// Set the scheduling class.
    #[must_use]
    pub const fn with_priority(mut self, priority: DownloadPriority) -> Self {
        self.priority = priority;
        self
    }

    /// Add a request header. Values are redacted from [`fmt::Debug`] output.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Attach the task to a persisted session.
    #[must_use]
    pub fn with_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Validate the URL, destination and hashes before anything is persisted.
    pub(crate) fn validate(&self) -> Result<ValidatedTask, DownloadError> {
        let url = Url::parse(&self.url).map_err(|_| DownloadError::InvalidUrl {
            reason: "not a valid absolute URL".to_owned(),
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(DownloadError::InvalidUrl {
                reason: "only http and https are supported".to_owned(),
            });
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(DownloadError::InvalidUrl {
                reason: "credentials in the URL are not allowed; use headers".to_owned(),
            });
        }
        if self.destination.as_os_str().is_empty() {
            return Err(DownloadError::InvalidDestination {
                path: String::new(),
                reason: "destination is empty".to_owned(),
            });
        }
        if self.destination.to_str().is_none() {
            return Err(DownloadError::InvalidDestination {
                path: self.destination.display().to_string(),
                reason: "destination is not valid UTF-8".to_owned(),
            });
        }
        if self
            .destination
            .file_name()
            .is_none_or(|name| name.is_empty())
        {
            return Err(DownloadError::InvalidDestination {
                path: self.destination.display().to_string(),
                reason: "destination must name a file".to_owned(),
            });
        }

        let sha1 = self
            .expected_sha1
            .as_deref()
            .map(|digest| {
                ContentHash::new(HashAlgorithm::Sha1, digest).map_err(|_| {
                    DownloadError::InvalidHash {
                        field: "expected_sha1",
                        reason: "expected a 40-character SHA-1 hex digest".to_owned(),
                    }
                })
            })
            .transpose()?;
        let sha256 = self
            .expected_sha256
            .as_deref()
            .map(|digest| {
                ContentHash::new(HashAlgorithm::Sha256, digest).map_err(|_| {
                    DownloadError::InvalidHash {
                        field: "expected_sha256",
                        reason: "expected a 64-character SHA-256 hex digest".to_owned(),
                    }
                })
            })
            .transpose()?;

        let host = url.host_str().ok_or_else(|| DownloadError::InvalidUrl {
            reason: "URL has no host".to_owned(),
        })?;
        let host = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };

        Ok(ValidatedTask {
            url,
            host,
            destination: self.destination.clone(),
            expected_size: self.expected_size,
            sha1,
            sha256,
        })
    }
}

impl fmt::Debug for DownloadTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloadTask")
            .field("id", &self.id)
            .field("url", &redact_url(&self.url))
            .field("destination", &self.destination)
            .field("expected_size", &self.expected_size)
            .field("expected_sha1", &self.expected_sha1)
            .field("expected_sha256", &self.expected_sha256)
            .field("priority", &self.priority)
            .field("headers", &format_args!("{} redacted", self.headers.len()))
            .field("session_id", &self.session_id)
            .finish()
    }
}

/// A task whose inputs are known to be safe to use.
#[derive(Clone)]
pub(crate) struct ValidatedTask {
    pub(crate) url: Url,
    pub(crate) host: String,
    pub(crate) destination: PathBuf,
    pub(crate) expected_size: Option<u64>,
    pub(crate) sha1: Option<ContentHash>,
    pub(crate) sha256: Option<ContentHash>,
}

impl fmt::Debug for ValidatedTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedTask")
            .field("host", &self.host)
            .field("destination", &self.destination)
            .field("expected_size", &self.expected_size)
            .field("expected_sha1", &self.sha1)
            .field("expected_sha256", &self.sha256)
            .finish_non_exhaustive()
    }
}

/// Progress snapshot for one task.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadProgress {
    /// Task id.
    pub id: TaskId,
    /// Remote host (no userinfo, no query).
    pub host: String,
    /// Destination path.
    pub destination: PathBuf,
    /// Current state.
    pub state: DownloadState,
    /// Bytes accepted so far, including a resumed prefix.
    pub downloaded_bytes: u64,
    /// Total bytes when known.
    pub total_bytes: Option<u64>,
    /// Recent transfer speed in bytes per second.
    pub speed_bytes_per_sec: f64,
    /// Estimated remaining time when a speed is known.
    pub eta: Option<Duration>,
    /// Attempts started so far.
    pub attempts: u32,
    /// Scheduling class.
    pub priority: DownloadPriority,
    /// Last failure message, cleared on resume/retry.
    pub error: Option<String>,
}

impl DownloadProgress {
    /// Completion in `0.0..=1.0`, or `0.0` when the total is unknown.
    pub fn fraction(&self) -> f64 {
        let Some(total) = self.total_bytes.filter(|total| *total > 0) else {
            return 0.0;
        };
        (self.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0)
    }

    /// Completion in percent.
    pub fn percent(&self) -> f64 {
        self.fraction() * 100.0
    }
}

/// Coarse error class, stable enough for a UI to act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCategory {
    /// URL or destination rejected before any work started.
    InvalidInput,
    /// Connection reset, DNS failure, TLS failure.
    Network,
    /// Connect or read timeout.
    Timeout,
    /// 401/403.
    Authorization,
    /// 404.
    NotFound,
    /// 429.
    RateLimited,
    /// 5xx.
    Server,
    /// The local queue is at its configured cap.
    Busy,
    /// Redirect budget exhausted.
    Redirect,
    /// Not enough free space.
    Disk,
    /// Size or digest mismatch.
    Integrity,
    /// User cancellation.
    Cancelled,
    /// Local filesystem or database failure.
    Storage,
    /// Internal task/state problem.
    Internal,
}

impl ErrorCategory {
    /// Stable label for logs and events.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::Authorization => "authorization",
            Self::NotFound => "not_found",
            Self::RateLimited => "rate_limited",
            Self::Server => "server",
            Self::Busy => "busy",
            Self::Redirect => "redirect",
            Self::Disk => "disk",
            Self::Integrity => "integrity",
            Self::Cancelled => "cancelled",
            Self::Storage => "storage",
            Self::Internal => "internal",
        }
    }
}

/// Everything that can go wrong while moving bytes to disk.
#[derive(Debug, Error)]
pub enum DownloadError {
    /// The URL is not an absolute http(s) URL or carries credentials.
    #[error("invalid download URL: {reason}")]
    InvalidUrl {
        /// Why it was rejected.
        reason: String,
    },

    /// The destination cannot be used.
    #[error("invalid download destination `{path}`: {reason}")]
    InvalidDestination {
        /// Offending path.
        path: String,
        /// Why it was rejected.
        reason: String,
    },

    /// An expected digest is malformed.
    #[error("invalid {field}: {reason}")]
    InvalidHash {
        /// Which field failed.
        field: &'static str,
        /// Why it failed.
        reason: String,
    },

    /// Connection reset, DNS or TLS error.
    #[error("network error talking to {host}: {message}")]
    Network {
        /// Remote host.
        host: String,
        /// Error text without the request URL.
        message: String,
    },

    /// Connect or per-read timeout.
    #[error("timed out downloading from {host}")]
    Timeout {
        /// Remote host.
        host: String,
    },

    /// 401: credentials are required or were rejected.
    #[error("authentication required (401) by {host}")]
    Unauthorized {
        /// Remote host.
        host: String,
    },

    /// 403: the server refuses this client.
    #[error("access denied (403) by {host}")]
    Forbidden {
        /// Remote host.
        host: String,
    },

    /// 404: the artifact is gone.
    #[error("not found (404) at {host}")]
    NotFound {
        /// Remote host.
        host: String,
    },

    /// 429: slow down.
    #[error("rate limited (429) by {host}")]
    RateLimited {
        /// Remote host.
        host: String,
        /// Server-provided delay, if any.
        retry_after: Option<Duration>,
    },

    /// 5xx: the origin or a proxy failed.
    #[error("server error {status} from {host}")]
    ServerError {
        /// Remote host.
        host: String,
        /// HTTP status.
        status: u16,
    },

    /// Any other non-success status.
    #[error("unexpected HTTP status {status} from {host}")]
    HttpStatus {
        /// Remote host.
        host: String,
        /// HTTP status.
        status: u16,
    },

    /// The redirect chain hit the configured limit.
    #[error("redirect limit exceeded for {host}")]
    RedirectLimit {
        /// Remote host.
        host: String,
    },

    /// Preflight says the target volume is too full.
    #[error("not enough disk space for `{path}`: need {needed} bytes, {available} available")]
    DiskFull {
        /// Destination path.
        path: String,
        /// Bytes required (file plus reserve).
        needed: u64,
        /// Bytes currently available.
        available: u64,
    },

    /// The bytes hash to something else.
    #[error("hash mismatch for `{path}`: expected {expected}, got {actual}")]
    HashMismatch {
        /// Destination path.
        path: String,
        /// Expected digest.
        expected: String,
        /// Computed digest.
        actual: String,
    },

    /// The bytes are the wrong length.
    #[error("size mismatch for `{path}`: expected {expected} bytes, got {actual}")]
    SizeMismatch {
        /// Destination path.
        path: String,
        /// Expected size.
        expected: u64,
        /// Actual size.
        actual: u64,
    },

    /// The body is larger than the configured download ceiling.
    #[error("response body exceeds the {limit} byte download limit")]
    BodyTooLarge {
        /// Configured ceiling.
        limit: u64,
    },

    /// The user cancelled the task.
    #[error("download was cancelled")]
    Cancelled,

    /// A local filesystem operation failed.
    #[error("i/o error at `{path}`: {source}")]
    Io {
        /// Path involved.
        path: String,
        /// Operating-system error.
        #[source]
        source: io::Error,
    },

    /// A shared helper rejected an operation.
    #[error(transparent)]
    Utils(#[from] launcher_utils::UtilsError),

    /// The database rejected a read or write.
    #[error(transparent)]
    Database(#[from] DbError),

    /// The content-addressed store rejected a put or link.
    #[error(transparent)]
    Storage(#[from] StorageError),

    /// No live task with this id.
    #[error("download task `{id}` was not found")]
    TaskNotFound {
        /// Requested id.
        id: String,
    },

    /// The task is in a state that does not allow this action.
    #[error("download task `{id}` is {state}")]
    InvalidState {
        /// Task id.
        id: String,
        /// Current state.
        state: &'static str,
    },

    /// The same destination is already used by a different transfer.
    #[error("destination `{destination}` is already owned by another download")]
    DestinationConflict {
        /// Destination path.
        destination: String,
    },

    /// The manager has been shut down.
    #[error("download manager is shut down")]
    Shutdown,

    /// The pending-task cap was reached; retry after some work finishes.
    #[error("download queue is full ({limit} pending tasks)")]
    QueueFull {
        /// Configured cap.
        limit: usize,
    },

    /// A blocking helper task failed to join.
    #[error("background task failed: {0}")]
    Join(String),

    /// The HTTP client could not be built.
    #[error("could not create the HTTP client: {0}")]
    Client(String),

    /// The configured proxy URL was rejected.
    #[error("invalid proxy URL: {reason}")]
    InvalidProxy {
        /// Why it was rejected.
        reason: String,
    },

    /// Live concurrency/rate limits were rejected.
    #[error("invalid download limits: {reason}")]
    InvalidLimits {
        /// Why they were rejected.
        reason: String,
    },
}

impl DownloadError {
    /// Coarse class for UI and metrics.
    pub const fn category(&self) -> ErrorCategory {
        match self {
            Self::InvalidUrl { .. }
            | Self::InvalidDestination { .. }
            | Self::InvalidHash { .. }
            | Self::InvalidProxy { .. }
            | Self::InvalidLimits { .. } => ErrorCategory::InvalidInput,
            Self::Network { .. } => ErrorCategory::Network,
            Self::Timeout { .. } => ErrorCategory::Timeout,
            Self::Unauthorized { .. } | Self::Forbidden { .. } => ErrorCategory::Authorization,
            Self::NotFound { .. } => ErrorCategory::NotFound,
            Self::RateLimited { .. } => ErrorCategory::RateLimited,
            Self::ServerError { .. } | Self::HttpStatus { .. } => ErrorCategory::Server,
            Self::QueueFull { .. } => ErrorCategory::Busy,
            Self::RedirectLimit { .. } => ErrorCategory::Redirect,
            Self::DiskFull { .. } => ErrorCategory::Disk,
            Self::HashMismatch { .. } | Self::SizeMismatch { .. } => ErrorCategory::Integrity,
            Self::BodyTooLarge { .. } => ErrorCategory::Integrity,
            Self::Cancelled => ErrorCategory::Cancelled,
            Self::Io { .. }
            | Self::Utils(_)
            | Self::Database(_)
            | Self::Storage(_)
            | Self::Join(_) => ErrorCategory::Storage,
            Self::TaskNotFound { .. }
            | Self::InvalidState { .. }
            | Self::DestinationConflict { .. }
            | Self::Shutdown
            | Self::Client(_) => ErrorCategory::Internal,
        }
    }

    /// Whether a later attempt has a real chance to succeed.
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Network { .. }
                | Self::Timeout { .. }
                | Self::RateLimited { .. }
                | Self::ServerError { .. }
                | Self::QueueFull { .. }
        )
    }

    /// Build an [`DownloadError::Io`] with the path attached.
    pub(crate) fn io(path: impl fmt::Display, source: io::Error) -> Self {
        Self::Io {
            path: path.to_string(),
            source,
        }
    }
}

/// Strip userinfo and query from a URL before it can reach any log or message.
pub(crate) fn redact_url(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("<unknown>");
            let path = url.path();
            match url.port() {
                Some(port) => format!("{}://{host}:{port}{path}", url.scheme()),
                None => format!("{}://{host}{path}", url.scheme()),
            }
        }
        Err(_) => "<invalid url>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_rank_orders_critical_first() {
        assert!(DownloadPriority::Critical.rank() < DownloadPriority::Normal.rank());
        assert!(DownloadPriority::Normal.rank() < DownloadPriority::Background.rank());
    }

    #[test]
    fn state_terminal_and_active_flags() {
        assert!(DownloadState::Completed.is_terminal());
        assert!(DownloadState::Failed.is_terminal());
        assert!(DownloadState::Cancelled.is_terminal());
        assert!(!DownloadState::Queued.is_terminal());
        assert!(DownloadState::Active.is_active());
        assert!(DownloadState::Verifying.is_active());
        assert!(!DownloadState::Paused.is_active());
    }

    #[test]
    fn validate_rejects_bad_inputs() {
        let base = DownloadTask::new("https://example.com/a.jar", "target/a.jar");
        assert!(base.validate().is_ok());

        let bad_scheme = DownloadTask::new("file:///etc/passwd", "target/a");
        assert!(bad_scheme.validate().is_err());

        let creds = DownloadTask::new("https://user:pass@example.com/a", "target/a");
        assert!(creds.validate().is_err());

        let bad_hash = base.clone().with_expected_sha256("00");
        assert!(bad_hash.validate().is_err());

        let no_file = DownloadTask::new("https://example.com/a", "");
        assert!(no_file.validate().is_err());
    }

    #[test]
    fn debug_redacts_headers_and_queries() {
        let task = DownloadTask::new("https://example.com/a?token=secret", "target/a")
            .with_header("Authorization", "Bearer secret");
        let rendered = format!("{task:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("redacted"));
    }

    #[test]
    fn progress_fraction_is_bounded() {
        let progress = DownloadProgress {
            id: "x".to_owned(),
            host: "h".to_owned(),
            destination: PathBuf::from("f"),
            state: DownloadState::Active,
            downloaded_bytes: 50,
            total_bytes: Some(200),
            speed_bytes_per_sec: 10.0,
            eta: Some(Duration::from_secs(15)),
            attempts: 1,
            priority: DownloadPriority::Normal,
            error: None,
        };
        assert!((progress.fraction() - 0.25).abs() < f64::EPSILON);
        assert!((progress.percent() - 25.0).abs() < f64::EPSILON);
        assert_eq!(
            DownloadProgress {
                total_bytes: None,
                ..progress
            }
            .fraction(),
            0.0
        );
    }

    #[test]
    fn redaction_removes_query_and_userinfo() {
        assert_eq!(
            redact_url("https://user:pw@example.com:8443/a/b?token=x"),
            "https://example.com:8443/a/b"
        );
        assert_eq!(redact_url("not a url"), "<invalid url>");
    }
}
