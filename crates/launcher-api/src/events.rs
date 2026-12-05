//! The one event stream the UI subscribes to.
//!
//! Every lower crate owns its own typed stream. The facade subscribes to each of them
//! once, stamps a stable [`OperationId`] and republishes a single [`LauncherEvent`]
//! enum. Progress events are throttled per key so a fast transfer cannot flood the
//! gpui main thread: at most one update per [`MIN_PROGRESS_INTERVAL`], or when the
//! completion jumped by at least [`MIN_PROGRESS_DELTA`].
//!
//! Nothing sensitive is copied into an event: no tokens, request headers, URLs with
//! query strings, or file contents beyond the already-redacted game log lines.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use launcher_core::DomainEvent;
use launcher_download::DownloadEvent;
use launcher_install::InstallEvent;
use launcher_launch::LaunchEvent;
use launcher_runtime::RuntimeEvent;
use launcher_utils::OperationId;
use serde::{Deserialize, Serialize};

use crate::error::ApiErrorSummary;

/// Minimum wall-clock time between two progress events for the same key.
pub const MIN_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Minimum fraction change that bypasses the interval check.
pub const MIN_PROGRESS_DELTA: f64 = 0.01;

/// One event delivered to the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LauncherEvent {
    /// Instance/installation domain event from `launcher-core`.
    Domain {
        /// Operation that produced the event.
        operation: OperationId,
        /// The domain event, already serializable.
        event: DomainEvent,
    },
    /// Installation engine event.
    Installation {
        /// Operation that started the attempt.
        operation: OperationId,
        /// Installation event.
        event: InstallEvent,
    },
    /// Download manager event.
    Download {
        /// Operation that enqueued the task.
        operation: OperationId,
        /// Download event without private destinations.
        event: DownloadEventView,
    },
    /// Game process event.
    Process {
        /// Operation that launched or controlled the process.
        operation: OperationId,
        /// Process event.
        event: ProcessEventView,
    },
    /// Java runtime event.
    Runtime {
        /// Runtime command that owns the context.
        operation: OperationId,
        /// Runtime event.
        event: RuntimeEventView,
    },
    /// A metadata catalog was fetched.
    Metadata {
        /// Command operation.
        operation: OperationId,
        /// Which catalog.
        resource: MetadataResource,
        /// Number of rows returned.
        count: usize,
    },
    /// Maintenance progress (GC, relocation, integrity, backup, import/export).
    Maintenance {
        /// Command operation.
        operation: OperationId,
        /// Phase.
        phase: MaintenancePhase,
        /// Items or bytes done.
        done: u64,
        /// Items or bytes expected; zero when unknown.
        total: u64,
        /// Short non-secret detail.
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Account lifecycle.
    Account {
        /// Command operation.
        operation: OperationId,
        /// What changed.
        event: AccountEvent,
    },
    /// A diagnostic notice worth showing.
    Diagnostics {
        /// Command operation.
        operation: OperationId,
        /// Severity.
        level: DiagnosticLevel,
        /// Human-readable, already scrubbed message.
        message: String,
    },
    /// Modpack workflow progress: import, export, publish or sync.
    Pack {
        /// Command operation.
        operation: OperationId,
        /// What the pack workflow reported.
        event: PackEventView,
    },
    /// A background operation failed; the UI can show a toast with a stable code.
    Error {
        /// Operation that failed.
        operation: OperationId,
        /// Typed error summary.
        error: ApiErrorSummary,
    },
}

/// Metadata catalogs the facade can list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataResource {
    /// Minecraft version manifest.
    MinecraftVersions,
    /// Loader versions for a game version.
    LoaderVersions,
    /// Java runtimes.
    JavaRuntimes,
}

/// Maintenance phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenancePhase {
    /// Work started.
    Started,
    /// Work progressed.
    Progress,
    /// Work finished successfully.
    Finished,
    /// Work failed.
    Failed,
}

/// Account lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AccountEvent {
    /// An account was stored.
    Added {
        /// Local account id.
        account_id: uuid::Uuid,
        /// Provider (`microsoft` or `offline`).
        provider: String,
    },
    /// An account was removed.
    Removed {
        /// Local account id.
        account_id: uuid::Uuid,
    },
    /// The active account changed.
    ActiveChanged {
        /// New active account, or `None`.
        account_id: Option<uuid::Uuid>,
    },
    /// A session was refreshed.
    Refreshed {
        /// Local account id.
        account_id: uuid::Uuid,
        /// Unix expiry of the session.
        expires_at: i64,
    },
}

/// Which pack workflow is reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackStage {
    /// Detecting and importing a pack.
    Import,
    /// Reviewing an imported pack without installing it.
    Review,
    /// Installing a pack into an instance.
    Install,
    /// Writing a pack archive or directory.
    Export,
    /// Checking, applying or rolling back an update.
    Sync,
    /// Scanning, planning and publishing a pack.
    Publish,
    /// Validating or inspecting a pack for trust.
    Trust,
}

impl PackStage {
    /// Stable token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Review => "review",
            Self::Install => "install",
            Self::Export => "export",
            Self::Sync => "sync",
            Self::Publish => "publish",
            Self::Trust => "trust",
        }
    }
}

/// Pack workflow progress without paths that could carry credentials.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PackEventView {
    /// Work started.
    Started {
        /// Workflow stage.
        stage: PackStage,
        /// Format token, when it is already known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
    },
    /// Counted progress inside a stage.
    Progress {
        /// Workflow stage.
        stage: PackStage,
        /// Short phase token (`detect`, `download`, `commit`, ...).
        phase: String,
        /// Items or bytes done.
        done: u64,
        /// Items or bytes expected; zero when unknown.
        total: u64,
        /// Short non-secret detail.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Review or preview is ready and nothing was installed or published.
    Ready {
        /// Workflow stage.
        stage: PackStage,
        /// Format token.
        format: String,
        /// Artifacts the plan includes.
        artifacts: u64,
        /// Override files the plan includes.
        overrides: u64,
        /// Bytes that will be transferred.
        download_bytes: u64,
        /// Unresolved provider files, if any.
        unresolved: u64,
        /// Whether the operation can continue without a user decision.
        ready: bool,
    },
    /// The workflow finished.
    Finished {
        /// Workflow stage.
        stage: PackStage,
        /// Artifacts written or installed, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifacts: Option<u64>,
        /// Bytes transferred or written, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
        /// Commit id for a publish, when one exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        /// Tag for a publish, when one exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    },
    /// A stage found decisions the user has to make.
    Conflicts {
        /// Workflow stage.
        stage: PackStage,
        /// Number of conflicts.
        count: u64,
        /// Bounded conflict paths (no absolute paths, no secrets).
        #[serde(default)]
        paths: Vec<String>,
    },
    /// The workflow was cancelled.
    Cancelled {
        /// Workflow stage.
        stage: PackStage,
    },
}

impl PackEventView {
    /// Stable key and fraction used by the progress throttle.
    pub fn progress_key(&self) -> Option<(String, f64)> {
        match self {
            Self::Progress {
                stage,
                phase,
                done,
                total,
                ..
            } => {
                let fraction = if *total > 0 {
                    *done as f64 / *total as f64
                } else {
                    0.0
                };
                Some((
                    format!("pack-{}-{phase}", stage.as_str()),
                    fraction.clamp(0.0, 1.0),
                ))
            }
            _ => None,
        }
    }
}

/// Diagnostic severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticLevel {
    /// Informational.
    Info,
    /// Recoverable problem.
    Warning,
    /// Failure.
    Error,
}

/// Download lifecycle without destinations or headers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DownloadEventView {
    /// Task accepted.
    Queued {
        /// Task id.
        id: String,
        /// Remote host.
        host: String,
        /// Scheduling class.
        priority: DownloadPriorityView,
    },
    /// Transfer started.
    Started {
        /// Task id.
        id: String,
        /// Remote host.
        host: String,
        /// Expected total.
        total_bytes: Option<u64>,
    },
    /// Progress.
    Progress {
        /// Task id.
        id: String,
        /// Remote host.
        host: String,
        /// Bytes on disk.
        downloaded_bytes: u64,
        /// Total bytes.
        total_bytes: Option<u64>,
        /// Recent speed.
        speed_bytes_per_sec: f64,
        /// Estimated remaining seconds.
        eta_seconds: Option<u64>,
    },
    /// Bytes are being verified.
    Verifying {
        /// Task id.
        id: String,
        /// Remote host.
        host: String,
    },
    /// Verified and committed.
    Completed {
        /// Task id.
        id: String,
        /// Remote host.
        host: String,
        /// Final bytes.
        bytes: u64,
        /// Duration in milliseconds.
        duration_ms: u64,
    },
    /// Failed.
    Failed {
        /// Task id.
        id: String,
        /// Remote host.
        host: String,
        /// Coarse class.
        category: String,
        /// Scrubbed message.
        message: String,
        /// Whether an explicit retry can work.
        retryable: bool,
    },
    /// Cancelled.
    Cancelled {
        /// Task id.
        id: String,
        /// Remote host.
        host: String,
    },
    /// Paused with a resumable prefix.
    Paused {
        /// Task id.
        id: String,
        /// Remote host.
        host: String,
        /// Bytes kept.
        downloaded_bytes: u64,
    },
}

/// Scheduling class for the UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadPriorityView {
    /// Needed before the next step.
    Critical,
    /// Regular work.
    #[default]
    Normal,
    /// Prefetch.
    Background,
}

impl From<launcher_download::DownloadPriority> for DownloadPriorityView {
    fn from(value: launcher_download::DownloadPriority) -> Self {
        match value {
            launcher_download::DownloadPriority::Critical => Self::Critical,
            launcher_download::DownloadPriority::Normal => Self::Normal,
            launcher_download::DownloadPriority::Background => Self::Background,
        }
    }
}

impl DownloadEventView {
    /// Convert one manager event.
    pub fn from_event(event: &DownloadEvent) -> Self {
        match event {
            DownloadEvent::Queued { id, host, priority } => Self::Queued {
                id: id.clone(),
                host: host.clone(),
                priority: (*priority).into(),
            },
            DownloadEvent::Started {
                id,
                host,
                total_bytes,
                ..
            } => Self::Started {
                id: id.clone(),
                host: host.clone(),
                total_bytes: *total_bytes,
            },
            DownloadEvent::Progress {
                id,
                host,
                downloaded_bytes,
                total_bytes,
                speed_bytes_per_sec,
                eta_seconds,
            } => Self::Progress {
                id: id.clone(),
                host: host.clone(),
                downloaded_bytes: *downloaded_bytes,
                total_bytes: *total_bytes,
                speed_bytes_per_sec: *speed_bytes_per_sec,
                eta_seconds: *eta_seconds,
            },
            DownloadEvent::Verifying { id, host } => Self::Verifying {
                id: id.clone(),
                host: host.clone(),
            },
            DownloadEvent::Completed {
                id,
                host,
                bytes,
                duration_ms,
                ..
            } => Self::Completed {
                id: id.clone(),
                host: host.clone(),
                bytes: *bytes,
                duration_ms: *duration_ms,
            },
            DownloadEvent::Failed {
                id,
                host,
                category,
                message,
                retryable,
            } => Self::Failed {
                id: id.clone(),
                host: host.clone(),
                category: category.as_str().to_owned(),
                message: crate::error::scrub_text(message.clone()),
                retryable: *retryable,
            },
            DownloadEvent::Cancelled { id, host } => Self::Cancelled {
                id: id.clone(),
                host: host.clone(),
            },
            DownloadEvent::Paused {
                id,
                host,
                downloaded_bytes,
            } => Self::Paused {
                id: id.clone(),
                host: host.clone(),
                downloaded_bytes: *downloaded_bytes,
            },
        }
    }

    /// Stable key used by the throttle.
    pub fn progress_key(&self) -> Option<(&str, f64)> {
        match self {
            Self::Progress {
                id,
                downloaded_bytes,
                total_bytes,
                ..
            } => {
                let fraction = total_bytes
                    .filter(|total| *total > 0)
                    .map_or(0.0, |total| *downloaded_bytes as f64 / total as f64);
                Some((id, fraction.clamp(0.0, 1.0)))
            }
            _ => None,
        }
    }
}

/// Process lifecycle without log file paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProcessEventView {
    /// Child spawned.
    Started {
        /// Launcher process id.
        process_id: String,
        /// Operating-system pid.
        os_pid: u32,
        /// Owning instance.
        instance: String,
    },
    /// One redacted line.
    Output {
        /// Launcher process id.
        process_id: String,
        /// Source pipe.
        stream: String,
        /// Redacted text, truncated to a sane event size.
        line: String,
    },
    /// Child exited.
    Exited {
        /// Launcher process id.
        process_id: String,
        /// Operating-system pid.
        os_pid: u32,
        /// Exit code, when reported.
        exit_code: Option<i32>,
        /// Zero exit code.
        success: bool,
    },
    /// Native directory cleaned.
    NativesCleaned {
        /// Launcher process id.
        process_id: String,
        /// Whether the directory was removed.
        removed: bool,
    },
}

impl ProcessEventView {
    /// Convert a launch event.
    pub fn from_event(event: &LaunchEvent) -> Self {
        match event {
            LaunchEvent::ProcessStarted {
                process_id,
                os_pid,
                instance,
            } => Self::Started {
                process_id: process_id.to_string(),
                os_pid: *os_pid,
                instance: instance.to_string(),
            },
            LaunchEvent::Output {
                process_id,
                stream,
                line,
            } => Self::Output {
                process_id: process_id.to_string(),
                stream: stream.as_str().to_owned(),
                line: truncate_event_text(line, 8 * 1024),
            },
            LaunchEvent::ProcessExited {
                process_id,
                os_pid,
                exit_code,
                success,
            } => Self::Exited {
                process_id: process_id.to_string(),
                os_pid: *os_pid,
                exit_code: *exit_code,
                success: *success,
            },
            LaunchEvent::NativesCleaned {
                process_id,
                removed,
                ..
            } => Self::NativesCleaned {
                process_id: process_id.to_string(),
                removed: *removed,
            },
        }
    }
}

/// Runtime lifecycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeEventView {
    /// Discovery began.
    DiscoveryStarted,
    /// Discovery finished.
    DiscoveryFinished {
        /// Runtimes found.
        found: usize,
        /// Non-fatal warnings.
        warnings: usize,
    },
    /// Install/update progress.
    InstallProgress {
        /// Stage.
        phase: String,
        /// Files done.
        files_done: usize,
        /// Files expected.
        files_total: usize,
        /// Bytes done.
        bytes_done: u64,
        /// Bytes expected.
        bytes_total: u64,
    },
    /// Runtime installed.
    Installed {
        /// Runtime id.
        id: String,
        /// Full version.
        version: String,
        /// Java major.
        major: u32,
    },
    /// Runtime verified.
    Verified {
        /// Runtime id.
        id: String,
        /// Still usable.
        healthy: bool,
    },
    /// Runtime removed.
    Removed {
        /// Runtime id.
        id: String,
    },
    /// Runtime operation failed.
    Failed {
        /// Scrubbed message.
        message: String,
    },
}

impl RuntimeEventView {
    /// Convert a runtime event.
    pub fn from_event(event: &RuntimeEvent) -> Self {
        match event {
            RuntimeEvent::DiscoveryStarted => Self::DiscoveryStarted,
            RuntimeEvent::DiscoveryFinished { found, warnings } => Self::DiscoveryFinished {
                found: *found,
                warnings: *warnings,
            },
            RuntimeEvent::InstallProgress(progress) => Self::InstallProgress {
                phase: progress.phase.as_str().to_owned(),
                files_done: progress.files_done,
                files_total: progress.files_total,
                bytes_done: progress.bytes_done,
                bytes_total: progress.bytes_total,
            },
            RuntimeEvent::Installed { id, version, major } => Self::Installed {
                id: id.clone(),
                version: version.clone(),
                major: *major,
            },
            RuntimeEvent::Verified { id, healthy } => Self::Verified {
                id: id.clone(),
                healthy: *healthy,
            },
            RuntimeEvent::Removed { id } => Self::Removed { id: id.clone() },
            RuntimeEvent::Failed { message } => Self::Failed {
                message: crate::error::scrub_text(message.clone()),
            },
        }
    }

    /// Stable key and fraction for throttling.
    pub fn progress_key(&self) -> Option<(String, f64)> {
        match self {
            Self::InstallProgress {
                files_done,
                files_total,
                bytes_done,
                bytes_total,
                ..
            } => {
                let fraction = if *bytes_total > 0 {
                    *bytes_done as f64 / *bytes_total as f64
                } else if *files_total > 0 {
                    *files_done as f64 / *files_total as f64
                } else {
                    0.0
                };
                Some(("runtime-install".to_owned(), fraction.clamp(0.0, 1.0)))
            }
            _ => None,
        }
    }
}

/// Scrub domain failure text before it enters the event stream.
pub(crate) fn sanitize_domain_event(event: DomainEvent) -> DomainEvent {
    match event {
        DomainEvent::InstallationFailed { context, message } => DomainEvent::InstallationFailed {
            context,
            message: crate::error::scrub_text(message),
        },
        other => other,
    }
}

/// Scrub installer failure text before it enters the event stream.
pub(crate) fn sanitize_install_event(event: InstallEvent) -> InstallEvent {
    match event {
        InstallEvent::StepFailed {
            installation_id,
            ordinal,
            step,
            message,
        } => InstallEvent::StepFailed {
            installation_id,
            ordinal,
            step,
            message: crate::error::scrub_text(message),
        },
        InstallEvent::Failed {
            installation_id,
            message,
        } => InstallEvent::Failed {
            installation_id,
            message: crate::error::scrub_text(message),
        },
        other => other,
    }
}

/// Per-key progress throttle shared by the event pumps.
#[derive(Debug, Default)]
pub struct ProgressThrottle {
    last: HashMap<String, (Instant, f64)>,
}

impl ProgressThrottle {
    /// Fresh throttle.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a progress sample should be published.
    ///
    /// The first sample and anything that moved by at least [`MIN_PROGRESS_DELTA`]
    /// always pass. Otherwise the sample waits for [`MIN_PROGRESS_INTERVAL`]. A value
    /// that went backwards (retry/resume) also passes so the UI never appears stuck.
    pub fn should_emit(&mut self, key: &str, fraction: f64) -> bool {
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let now = Instant::now();
        match self.last.get(key) {
            None => {
                self.last.insert(key.to_owned(), (now, fraction));
                true
            }
            Some((last, previous)) => {
                let elapsed = now.saturating_duration_since(*last);
                let advanced = (fraction - *previous).abs() >= MIN_PROGRESS_DELTA;
                let regressed = fraction < *previous;
                if elapsed >= MIN_PROGRESS_INTERVAL || advanced || regressed || fraction >= 1.0 {
                    self.last.insert(key.to_owned(), (now, fraction));
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Forget one key so the next sample is always published.
    pub fn reset(&mut self, key: &str) {
        self.last.remove(key);
    }

    /// Forget every key.
    pub fn clear(&mut self) {
        self.last.clear();
    }
}

fn truncate_event_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_owned();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_lets_the_first_sample_through() {
        let mut throttle = ProgressThrottle::new();
        assert!(throttle.should_emit("a", 0.1));
        assert!(!throttle.should_emit("a", 0.105));
        assert!(throttle.should_emit("a", 0.12));
        assert!(throttle.should_emit("a", 0.05));
        assert!(throttle.should_emit("a", 1.0));
    }

    #[test]
    fn event_text_truncation_respects_utf8() {
        let text = "абв".repeat(10);
        let out = truncate_event_text(&text, 5);
        assert!(out.ends_with("..."));
        assert!(out.len() <= 8);
    }
}
