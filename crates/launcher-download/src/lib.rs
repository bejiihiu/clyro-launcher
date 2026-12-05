//! Download manager.
//!
//! The single downloader for the launcher and the modpack ecosystem: bounded
//! scheduling, per-host concurrency and request throttling, retry with jitter,
//! resumable transfers, size/digest verification, content-addressed commits and
//! recovery of interrupted work.
//!
//! # Shape
//!
//! ```text
//! DownloadManager
//!   ├── Scheduler        priority queue, global + per-host caps
//!   ├── transfer         .part file, Range resume, hash-while-writing, commit
//!   ├── Transport        HttpTransport (reqwest) or a test socket server
//!   ├── launcher-db      download_tasks / download_sessions mirror
//!   └── CasStore         optional SHA-256 object store
//! ```
//!
//! # Guarantees
//!
//! - Bodies stream to disk; memory stays bounded by the HTTP chunk size.
//! - A file is visible at its destination only after size and digest checks pass.
//! - Identical transfers share one HTTP stream: keyed by SHA-256, SHA-1 or URL.
//! - `pause`/`cancel` stop at the next chunk boundary; `pause` keeps the `.part`.
//! - Header values are never persisted, logged or emitted in events.
//!
//! # Example
//!
//! ```no_run
//! use launcher_db::Database;
//! use launcher_download::{DownloadManager, DownloadManagerConfig, DownloadTask};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let database = Database::open("launcher.db")?;
//! let manager = DownloadManager::open(DownloadManagerConfig::default(), database).await?;
//! manager.start()?;
//!
//! let task = DownloadTask::new(
//!     "https://example.com/library.jar",
//!     "storage/libraries/library.jar",
//! )
//! .with_expected_size(1024);
//! let id = manager.enqueue(task).await?;
//! manager.wait(&id).await?;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod events;
pub mod http;
pub mod manager;
pub mod task;

mod persist;
mod scheduler;
mod transfer;

pub use events::{DownloadEvent, DownloadStats};
pub use http::{
    HttpConfig, HttpRequest, HttpTransport, ProxyUrlError, RateGate, Transport, TransportError,
    redact_proxy, validate_proxy_url,
};
pub use manager::{
    DownloadLimits, DownloadManager, DownloadManagerConfig, MAX_GLOBAL_CONCURRENCY,
    MAX_REQUESTS_PER_SECOND, NetworkSettings, RecoveryReport,
};
pub use scheduler::SchedulerConfig;
pub use task::{
    DownloadError, DownloadPriority, DownloadProgress, DownloadState, DownloadTask, ErrorCategory,
    TaskId,
};
