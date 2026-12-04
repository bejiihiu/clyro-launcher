//! Typed download events and aggregate stats.
//!
//! Events are delivered on a bounded `tokio::sync::broadcast` channel owned by the
//! manager. They carry ids and hosts only: no header values, no URLs with query
//! strings, no file contents.

use std::path::PathBuf;

use crate::task::{DownloadPriority, ErrorCategory, TaskId};

/// One lifecycle or progress notification.
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadEvent {
    /// Task accepted into the queue or attached as a dedup waiter.
    Queued {
        /// Task id.
        id: TaskId,
        /// Remote host.
        host: String,
        /// Scheduling class.
        priority: DownloadPriority,
    },
    /// A transfer started.
    Started {
        /// Task id.
        id: TaskId,
        /// Remote host.
        host: String,
        /// Final destination.
        destination: PathBuf,
        /// Expected total, when known.
        total_bytes: Option<u64>,
    },
    /// Bytes were accepted since the last report.
    Progress {
        /// Task id.
        id: TaskId,
        /// Remote host.
        host: String,
        /// Bytes on disk, including a resumed prefix.
        downloaded_bytes: u64,
        /// Total bytes, when known.
        total_bytes: Option<u64>,
        /// Recent speed in bytes per second.
        speed_bytes_per_sec: f64,
        /// Estimated remaining seconds, when a speed is known.
        eta_seconds: Option<u64>,
    },
    /// The transfer finished and verification is running.
    Verifying {
        /// Task id.
        id: TaskId,
        /// Remote host.
        host: String,
    },
    /// Verified and committed.
    Completed {
        /// Task id.
        id: TaskId,
        /// Remote host.
        host: String,
        /// Final destination.
        destination: PathBuf,
        /// Final size.
        bytes: u64,
        /// Wall-clock duration in milliseconds.
        duration_ms: u64,
    },
    /// Stopped after an unrecoverable error or an exhausted retry budget.
    Failed {
        /// Task id.
        id: TaskId,
        /// Remote host.
        host: String,
        /// Coarse class.
        category: ErrorCategory,
        /// Human-readable message with no secrets.
        message: String,
        /// Whether an explicit retry has a chance.
        retryable: bool,
    },
    /// Stopped by the user.
    Cancelled {
        /// Task id.
        id: TaskId,
        /// Remote host.
        host: String,
    },
    /// Paused by the user; the part file is kept.
    Paused {
        /// Task id.
        id: TaskId,
        /// Remote host.
        host: String,
        /// Bytes kept for resume.
        downloaded_bytes: u64,
    },
}

impl DownloadEvent {
    /// Task this event belongs to.
    pub fn id(&self) -> &str {
        match self {
            Self::Queued { id, .. }
            | Self::Started { id, .. }
            | Self::Progress { id, .. }
            | Self::Verifying { id, .. }
            | Self::Completed { id, .. }
            | Self::Failed { id, .. }
            | Self::Cancelled { id, .. }
            | Self::Paused { id, .. } => id,
        }
    }

    /// Remote host this event belongs to.
    pub fn host(&self) -> &str {
        match self {
            Self::Queued { host, .. }
            | Self::Started { host, .. }
            | Self::Progress { host, .. }
            | Self::Verifying { host, .. }
            | Self::Completed { host, .. }
            | Self::Failed { host, .. }
            | Self::Cancelled { host, .. }
            | Self::Paused { host, .. } => host,
        }
    }
}

/// Aggregate view for a status bar.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DownloadStats {
    /// Transfers that currently own a worker.
    pub active: usize,
    /// Tasks waiting for a worker or a dedup primary.
    pub queued: usize,
    /// Paused tasks.
    pub paused: usize,
    /// Completed tasks in this process.
    pub completed: usize,
    /// Failed tasks in this process.
    pub failed: usize,
    /// Cancelled tasks in this process.
    pub cancelled: usize,
    /// Sum of recent transfer speeds.
    pub speed_bytes_per_sec: f64,
    /// Sum of bytes already accepted.
    pub downloaded_bytes: u64,
    /// Sum of expected sizes for tasks that know them.
    pub total_bytes: u64,
}

impl DownloadStats {
    /// Completion of the known portion, `0.0..=1.0`.
    pub fn fraction(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.downloaded_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_accessors_and_stats() {
        let event = DownloadEvent::Started {
            id: "a".to_owned(),
            host: "example.com".to_owned(),
            destination: PathBuf::from("a"),
            total_bytes: Some(10),
        };
        assert_eq!(event.id(), "a");
        assert_eq!(event.host(), "example.com");

        let stats = DownloadStats {
            downloaded_bytes: 50,
            total_bytes: 200,
            ..DownloadStats::default()
        };
        assert!((stats.fraction() - 0.25).abs() < f64::EPSILON);
    }
}
