//! Installation progress events and cooperative cancellation.
//!
//! [`InstallEvent`] is the installation-specific stream. Where a matching
//! [`launcher_core::DomainEvent`] exists the engine also publishes that, so the
//! UI can render one consistent event bus. [`CancelToken`] is a cheap cloneable
//! flag with a waitable notification; it is not tied to a particular runtime
//! handle and never leaks a task.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use launcher_core::InstanceId;
use launcher_utils::Progress;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

/// One installation lifecycle or step notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum InstallEvent {
    /// Planning started.
    Started {
        /// Installation attempt.
        installation_id: String,
        /// Instance being installed.
        instance_id: InstanceId,
        /// Minecraft version.
        game_version: String,
        /// Loader id, when one is used.
        loader: Option<String>,
    },
    /// The plan was compiled and persisted.
    PlanReady {
        /// Installation attempt.
        installation_id: String,
        /// Generation that will be produced.
        generation: u64,
        /// Number of artifact files.
        artifacts: usize,
        /// Conservative byte estimate.
        estimated_disk_bytes: u64,
    },
    /// A previous attempt was resumed.
    Resumed {
        /// Installation attempt.
        installation_id: String,
        /// Generation being produced.
        generation: u64,
        /// Steps already completed.
        completed_steps: usize,
        /// Total steps.
        total_steps: usize,
    },
    /// One step started.
    StepStarted {
        /// Installation attempt.
        installation_id: String,
        /// Zero-based position in the plan.
        ordinal: u64,
        /// Step name.
        step: String,
        /// Short human detail (artifact id, index id).
        detail: Option<String>,
    },
    /// One step made progress.
    StepProgress {
        /// Installation attempt.
        installation_id: String,
        /// Zero-based position in the plan.
        ordinal: u64,
        /// Step name.
        step: String,
        /// Byte or item progress.
        progress: Progress,
    },
    /// One step finished.
    StepCompleted {
        /// Installation attempt.
        installation_id: String,
        /// Zero-based position in the plan.
        ordinal: u64,
        /// Step name.
        step: String,
        /// True when the step was already done and skipped.
        skipped: bool,
    },
    /// One step failed.
    StepFailed {
        /// Installation attempt.
        installation_id: String,
        /// Zero-based position in the plan.
        ordinal: u64,
        /// Step name.
        step: String,
        /// Failure summary.
        message: String,
    },
    /// The user cancelled the attempt.
    Cancelled {
        /// Installation attempt.
        installation_id: String,
        /// Steps completed before the cancel.
        completed_steps: usize,
        /// Total steps.
        total_steps: usize,
    },
    /// The generation committed.
    Committed {
        /// Installation attempt.
        installation_id: String,
        /// Live generation.
        generation: u64,
        /// Files in the committed tree.
        files: u64,
        /// Bytes in the committed tree.
        bytes: u64,
    },
    /// The attempt failed.
    Failed {
        /// Installation attempt.
        installation_id: String,
        /// Failure summary.
        message: String,
    },
    /// Crash recovery classified an attempt.
    Recovered {
        /// Installation attempt.
        installation_id: String,
        /// What recovery did.
        action: String,
        /// Generation, when known.
        generation: Option<u64>,
    },
}

impl InstallEvent {
    /// Installation attempt this event belongs to.
    pub fn installation_id(&self) -> &str {
        match self {
            Self::Started {
                installation_id, ..
            }
            | Self::PlanReady {
                installation_id, ..
            }
            | Self::Resumed {
                installation_id, ..
            }
            | Self::StepStarted {
                installation_id, ..
            }
            | Self::StepProgress {
                installation_id, ..
            }
            | Self::StepCompleted {
                installation_id, ..
            }
            | Self::StepFailed {
                installation_id, ..
            }
            | Self::Cancelled {
                installation_id, ..
            }
            | Self::Committed {
                installation_id, ..
            }
            | Self::Failed {
                installation_id, ..
            }
            | Self::Recovered {
                installation_id, ..
            } => installation_id,
        }
    }
}

#[derive(Debug, Default)]
struct CancelInner {
    flag: AtomicBool,
    notify: Notify,
}

/// Cooperative cancellation shared by the engine and its callers.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

impl CancelToken {
    /// A fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark the operation cancelled and wake every waiter.
    pub fn cancel(&self) {
        if !self.inner.flag.swap(true, Ordering::SeqCst) {
            self.inner.notify.notify_waiters();
            // a waiter may register between its flag check and its await; keep a
            // permit so that race cannot turn into a missed wakeup
            self.inner.notify.notify_one();
        }
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.inner.flag.load(Ordering::SeqCst)
    }

    /// Resolve once cancellation is requested.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            self.inner.notify.notified().await;
        }
    }
}
