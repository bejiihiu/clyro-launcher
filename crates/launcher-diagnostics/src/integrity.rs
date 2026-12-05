//! Integrity scanning and the repair orchestration on top of it.
//!
//! [`IntegrityService`] runs the read-only [`IntegrityScanner`], turns its findings
//! plus a caller-supplied catalog of downloadable files into a plan, fetches only
//! the bytes that are missing or corrupt through [`DownloadManager`], verifies them
//! again, ingests into the content-addressed store and restores references.
//!
//! # Guarantees
//!
//! - A file whose size and digest already match is never downloaded again. When the
//!   bytes are in the CAS but the layout link is missing, the link is restored from
//!   the CAS with no network access.
//! - Every staging path lives under `<data root>/cache/diagnostics/repair/`, never
//!   under an instance's `game/` directory, and a target that points there is
//!   rejected before any download starts.
//! - A failed target does not abort the run: it becomes a typed outcome and the
//!   final re-scan shows what is left.
//! - Cancellation is checked between steps and between retry attempts.
//!
//! # Example
//!
//! ```no_run
//! use launcher_core::InstanceId;
//! use launcher_diagnostics::integrity::{IntegrityService, RepairRequest};
//!
//! # async fn run(service: IntegrityService) -> Result<(), Box<dyn std::error::Error>> {
//! let instance = InstanceId::parse("survival")?;
//! let request = RepairRequest::new(instance);
//! let report = service.repair(request).await?;
//! println!("repaired {} items", report.repaired);
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use launcher_cache::{
    CacheConfig, CacheNamespace, CachePreset, LauncherCache, ResourceLease, TempFileGuard,
};
use launcher_core::InstanceId;
use launcher_db::StorageCategory;
use launcher_download::{DownloadManager, DownloadPriority, DownloadState, DownloadTask};
use launcher_storage::{
    IntegrityCode, IntegrityFinding, IntegrityReport, IntegrityRequest, IntegrityScanner,
    LinkPolicy, LocalStorage, ReferenceManager, ReferenceOwner, RepairAction, Severity,
    object_path,
};
use launcher_utils::{ContentHash, HashAlgorithm, OperationId, safe_join, verify_file};
use serde::{Deserialize, Serialize};

use crate::error::DiagnosticsError;
use crate::logging::spans;
use crate::metrics::{MetricsRegistry, names};

/// Where a repair run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairPhase {
    /// Measuring the instance before touching it.
    Scanning,
    /// Matching findings against the caller's catalog.
    Planning,
    /// Fetching missing or corrupt bytes.
    Downloading,
    /// Verifying and ingesting downloaded bytes.
    Verifying,
    /// Reattaching artifact references.
    RestoringReferences,
    /// Re-scanning to produce the after report.
    Rescanning,
    /// The run reached a terminal state.
    Done,
}

/// Progress notification for the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairProgress {
    /// Current phase.
    pub phase: RepairPhase,
    /// Completed steps.
    pub done: usize,
    /// Planned steps.
    pub total: usize,
    /// Target currently being worked on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Bytes fetched so far by this run.
    pub bytes_downloaded: u64,
}

impl RepairProgress {
    fn new(phase: RepairPhase, done: usize, total: usize, bytes: u64) -> Self {
        Self {
            phase,
            done,
            total,
            label: None,
            bytes_downloaded: bytes,
        }
    }
}

/// Synchronous progress observer. Must not block; the repair loop calls it inline.
pub type ProgressSink = Arc<dyn Fn(RepairProgress) + Send + Sync>;

/// Cooperative cancellation flag, shared with the UI.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    /// Create an uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation. Idempotent.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// True once [`CancellationToken::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// One file the repair run is allowed to fetch.
///
/// The catalog is the caller's knowledge of *where* bytes come from: the storage
/// scanner knows they are missing, but not their URL. Keep targets to system
/// content (libraries, assets, CAS objects); instance `game/` files are user data
/// and are rejected by [`IntegrityService::validate_target`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairTarget {
    /// Human label shown in progress and reports.
    pub label: String,
    /// `Libraries`, `Assets` or `Objects`.
    pub category: StorageCategory,
    /// Path relative to the category root; required for libraries and assets.
    pub relative: Option<PathBuf>,
    /// Expected size, when known.
    pub expected_size: Option<u64>,
    /// Expected digest used for verification.
    pub expected_hash: ContentHash,
    /// Absolute HTTP/HTTPS source.
    pub url: String,
    /// Reference purpose to restore for the instance (`library`, `asset`, ...).
    pub reference_purpose: Option<String>,
}

impl RepairTarget {
    /// Library or asset target.
    pub fn new(
        label: impl Into<String>,
        category: StorageCategory,
        relative: impl Into<PathBuf>,
        expected_hash: ContentHash,
        url: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            category,
            relative: Some(relative.into()),
            expected_size: None,
            expected_hash,
            url: url.into(),
            reference_purpose: None,
        }
    }

    /// CAS object target. The destination is derived from the hash.
    pub fn object(
        label: impl Into<String>,
        expected_hash: ContentHash,
        url: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            category: StorageCategory::Objects,
            relative: None,
            expected_size: None,
            expected_hash,
            url: url.into(),
            reference_purpose: None,
        }
    }

    /// Attach the expected size.
    #[must_use]
    pub const fn with_size(mut self, size: u64) -> Self {
        self.expected_size = Some(size);
        self
    }

    /// Attach a reference purpose that must exist for the instance.
    #[must_use]
    pub fn with_reference_purpose(mut self, purpose: impl Into<String>) -> Self {
        self.reference_purpose = Some(purpose.into());
        self
    }
}

/// Repair knobs.
#[derive(Debug, Clone)]
pub struct RepairConfig {
    /// Fetch attempts per target when verification fails.
    pub max_attempts: usize,
    /// Re-hash every planned destination after the download.
    pub verify_after_download: bool,
    /// Scheduling class for repair transfers.
    pub priority: DownloadPriority,
}

impl Default for RepairConfig {
    fn default() -> Self {
        Self {
            max_attempts: 2,
            verify_after_download: true,
            priority: DownloadPriority::Critical,
        }
    }
}

/// A repair request.
#[derive(Clone)]
pub struct RepairRequest {
    /// Scan parameters and extra expectations.
    pub integrity: IntegrityRequest,
    /// Files the service may fetch or link.
    pub targets: Vec<RepairTarget>,
    /// Cooperative cancellation.
    pub cancellation: CancellationToken,
    /// Optional progress observer.
    pub progress: Option<ProgressSink>,
}

impl RepairRequest {
    /// Request for one instance with hash verification and no catalog yet.
    pub fn new(instance: InstanceId) -> Self {
        Self {
            integrity: IntegrityRequest::new(instance),
            targets: Vec::new(),
            cancellation: CancellationToken::new(),
            progress: None,
        }
    }

    /// Replace the catalog.
    #[must_use]
    pub fn with_targets(mut self, targets: Vec<RepairTarget>) -> Self {
        self.targets = targets;
        self
    }

    /// Attach a cancellation token.
    #[must_use]
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Attach a progress observer.
    #[must_use]
    pub fn with_progress(mut self, progress: ProgressSink) -> Self {
        self.progress = Some(progress);
        self
    }

    fn emit(&self, phase: RepairPhase, done: usize, total: usize, bytes: u64) {
        if let Some(sink) = &self.progress {
            sink(RepairProgress::new(phase, done, total, bytes));
        }
    }
}

impl std::fmt::Debug for RepairRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepairRequest")
            .field("integrity", &self.integrity)
            .field("targets", &self.targets)
            .field("cancelled", &self.cancellation.is_cancelled())
            .field("has_progress", &self.progress.is_some())
            .finish()
    }
}

/// One planned repair action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairStep {
    /// Index into the request catalog.
    pub target: usize,
    /// Human label.
    pub label: String,
    /// Integrity code that triggered the step.
    pub code: IntegrityCode,
    /// Suggested action from the scan.
    pub action: RepairAction,
}

/// The plan the service would execute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairPlan {
    /// Instance being repaired.
    pub instance: InstanceId,
    /// Scan that produced the plan.
    pub before: IntegrityReport,
    /// Ordered actions.
    pub steps: Vec<RepairStep>,
    /// Findings that no catalog entry can fix.
    pub unmatched: Vec<IntegrityFinding>,
}

/// Outcome of one planned target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairStatus {
    /// Bytes were fetched or linked from the CAS.
    Repaired,
    /// The target was already valid and no download ran.
    AlreadyValid,
    /// No repair source exists for the finding.
    Unrepaired,
    /// The fetch or verification failed.
    Failed,
    /// The caller cancelled before or during the step.
    Cancelled,
}

/// What happened to one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairOutcome {
    /// Target label, when the step came from the catalog.
    pub label: String,
    /// Integrity code that triggered the step.
    pub code: Option<IntegrityCode>,
    /// Action attempted.
    pub action: RepairAction,
    /// Terminal status.
    pub status: RepairStatus,
    /// Fetch attempts used.
    pub attempts: u32,
    /// Bytes transferred for this target.
    pub bytes_downloaded: u64,
    /// Human detail for failures and unmatched findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Final repair report with the state before and after.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairReport {
    /// Instance that was repaired.
    pub instance: InstanceId,
    /// Scan before the repair.
    pub before: IntegrityReport,
    /// Scan after the repair.
    pub after: IntegrityReport,
    /// Per-target outcomes in plan order.
    pub outcomes: Vec<RepairOutcome>,
    /// Planned steps.
    pub planned: usize,
    /// Steps that fetched or linked something.
    pub repaired: usize,
    /// Steps that were already valid.
    pub skipped: usize,
    /// Findings without a repair source.
    pub unrepaired: usize,
    /// Steps that failed.
    pub failed: usize,
    /// Bytes fetched by this run.
    pub bytes_downloaded: u64,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// True when the caller cancelled before finishing.
    pub cancelled: bool,
}

impl RepairReport {
    /// True when the instance is healthy after the run.
    pub fn is_healthy(&self) -> bool {
        self.after.is_healthy()
    }

    /// True when the run removed every error/critical finding.
    pub fn resolved_everything(&self) -> bool {
        self.before.has_errors() && !self.after.has_errors()
    }
}

/// Scanner plus repair orchestration.
#[derive(Clone)]
pub struct IntegrityService {
    storage: LocalStorage,
    downloads: DownloadManager,
    config: RepairConfig,
    metrics: Option<MetricsRegistry>,
    cache: Option<LauncherCache>,
}

impl IntegrityService {
    /// Wrap a storage handle and a download manager.
    ///
    /// The manager should be opened with the same `CasStore` so a fetched file is
    /// ingested once; the service also ingests manually when the manager did not.
    pub fn new(storage: LocalStorage, downloads: DownloadManager) -> Self {
        let cache = match LauncherCache::open(CacheConfig::for_data_root(storage.data_root())) {
            Ok(cache) => Some(cache),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    data_root = %storage.data_root().display(),
                    "diagnostics cache could not be opened; repair staging is unavailable"
                );
                None
            }
        };
        let service = Self {
            storage,
            downloads,
            config: RepairConfig::default(),
            metrics: None,
            cache,
        };
        let _ = service.downloads.start();
        service
    }

    /// Replace the cache used for repair staging.
    #[must_use]
    pub fn with_cache(mut self, cache: LauncherCache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Replace the repair knobs.
    #[must_use]
    pub fn with_config(mut self, config: RepairConfig) -> Self {
        self.config = config;
        self
    }

    /// Record integrity and repair metrics in this registry.
    #[must_use]
    pub fn with_metrics(mut self, metrics: MetricsRegistry) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Storage handle behind the service.
    pub fn storage(&self) -> &LocalStorage {
        &self.storage
    }

    /// Composition of the repair config.
    pub fn config(&self) -> &RepairConfig {
        &self.config
    }

    /// Resolve and validate a target's destination without touching the network.
    ///
    /// Rejects non-system categories and any path that lands in instance or
    /// backup data.
    pub fn validate_target(&self, target: &RepairTarget) -> Result<PathBuf, DiagnosticsError> {
        self.destination(target)
    }

    /// Read-only scan with no repair side effects.
    pub async fn scan(
        &self,
        request: &IntegrityRequest,
    ) -> Result<IntegrityReport, DiagnosticsError> {
        let report = IntegrityScanner::new(self.storage.clone())
            .scan(request)
            .await?;
        Ok(report)
    }

    /// Build the plan without downloading anything.
    pub async fn plan(&self, request: &RepairRequest) -> Result<RepairPlan, DiagnosticsError> {
        let _span = spans::instance(&request.integrity.instance).entered();
        let before = self.scan(&request.integrity).await?;
        let (steps, unmatched) = self.match_steps(&before, request).await?;
        Ok(RepairPlan {
            instance: request.integrity.instance.clone(),
            before,
            steps,
            unmatched,
        })
    }

    /// Execute the plan, re-scan and return the before/after report.
    pub async fn repair(&self, request: RepairRequest) -> Result<RepairReport, DiagnosticsError> {
        let started = Instant::now();
        let instance = request.integrity.instance.clone();
        let _span = spans::instance(&instance).entered();
        let operation = OperationId::new();
        request.emit(RepairPhase::Scanning, 0, 0, 0);

        let before = self.scan(&request.integrity).await?;
        if let Some(metrics) = &self.metrics {
            for finding in &before.findings {
                metrics.record_integrity_failure(finding.code.as_str());
            }
        }

        request.emit(RepairPhase::Planning, 0, 0, 0);
        let (steps, unmatched) = self.match_steps(&before, &request).await?;
        let total = steps.len();
        request.emit(RepairPhase::Planning, 0, total, 0);

        let mut outcomes = Vec::with_capacity(steps.len() + unmatched.len());
        let mut bytes_downloaded = 0_u64;
        let mut cancelled = request.cancellation.is_cancelled();

        for (index, step) in steps.iter().enumerate() {
            if cancelled || request.cancellation.is_cancelled() {
                cancelled = true;
                outcomes.push(RepairOutcome {
                    label: step.label.clone(),
                    code: Some(step.code),
                    action: step.action,
                    status: RepairStatus::Cancelled,
                    attempts: 0,
                    bytes_downloaded: 0,
                    message: None,
                });
                continue;
            }
            let target = &request.targets[step.target];
            let outcome = self
                .execute_target(&request, step, target, operation, bytes_downloaded)
                .await;
            bytes_downloaded = bytes_downloaded.saturating_add(outcome.bytes_downloaded);
            if outcome.status == RepairStatus::Cancelled {
                cancelled = true;
            }
            if let Some(metrics) = &self.metrics {
                metrics.record_repair_item(status_label(outcome.status), outcome.bytes_downloaded);
                if outcome.bytes_downloaded > 0 {
                    metrics.add(names::DOWNLOAD_BYTES_TOTAL, outcome.bytes_downloaded);
                }
            }
            outcomes.push(outcome);
            request.emit(
                if cancelled {
                    RepairPhase::Done
                } else {
                    RepairPhase::Downloading
                },
                index + 1,
                total,
                bytes_downloaded,
            );
        }

        for finding in unmatched {
            if let Some(metrics) = &self.metrics {
                metrics.record_repair_item("unrepaired", 0);
            }
            outcomes.push(RepairOutcome {
                label: finding
                    .path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| finding.detail.clone()),
                code: Some(finding.code),
                action: finding.action,
                status: RepairStatus::Unrepaired,
                attempts: 0,
                bytes_downloaded: 0,
                message: Some(finding.detail),
            });
        }

        request.emit(RepairPhase::Rescanning, total, total, bytes_downloaded);
        let after = self.scan(&request.integrity).await?;
        request.emit(RepairPhase::Done, total, total, bytes_downloaded);

        let repaired = outcomes
            .iter()
            .filter(|outcome| outcome.status == RepairStatus::Repaired)
            .count();
        let skipped = outcomes
            .iter()
            .filter(|outcome| outcome.status == RepairStatus::AlreadyValid)
            .count();
        let failed = outcomes
            .iter()
            .filter(|outcome| outcome.status == RepairStatus::Failed)
            .count();
        let unrepaired = outcomes
            .iter()
            .filter(|outcome| outcome.status == RepairStatus::Unrepaired)
            .count();

        Ok(RepairReport {
            instance,
            before,
            after,
            outcomes,
            planned: total,
            repaired,
            skipped,
            unrepaired,
            failed,
            bytes_downloaded,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            cancelled,
        })
    }

    async fn match_steps(
        &self,
        before: &IntegrityReport,
        request: &RepairRequest,
    ) -> Result<(Vec<RepairStep>, Vec<IntegrityFinding>), DiagnosticsError> {
        let mut planned: BTreeMap<usize, RepairStep> = BTreeMap::new();
        let mut unmatched = Vec::new();

        let owner = ReferenceOwner::instance(&request.integrity.instance);
        let references = ReferenceManager::new(self.storage.database().clone())
            .list_for_owner(&owner)
            .await?;
        let mut referenced_hashes: Vec<(String, String)> = Vec::new();
        for reference in &references {
            if let Some(record) = self
                .storage
                .database()
                .artifacts()
                .get(&reference.artifact_id)
                .await?
            {
                referenced_hashes.push((reference.purpose.clone(), record.hash));
            }
        }

        let missing_reference = |target: &RepairTarget, known: &[(String, String)]| {
            if !matches!(
                target.expected_hash.algorithm,
                HashAlgorithm::Sha1 | HashAlgorithm::Sha256
            ) {
                return false;
            }
            target.reference_purpose.as_ref().is_some_and(|purpose| {
                !known
                    .iter()
                    .any(|(present, hash)| present == purpose && *hash == target.expected_hash.hex)
            })
        };

        for finding in &before.findings {
            match finding.action {
                RepairAction::RedownloadObject | RepairAction::ReinstallLibrary => {
                    let matched = finding.path.as_ref().and_then(|path| {
                        self.target_by_path(&request.targets, path)
                            .or_else(|| self.target_by_object(&request.targets, path))
                    });
                    match matched {
                        Some(target) => {
                            planned.entry(target).or_insert_with(|| RepairStep {
                                target,
                                label: request.targets[target].label.clone(),
                                code: finding.code,
                                action: finding.action,
                            });
                        }
                        None => unmatched.push(finding.clone()),
                    }
                }
                RepairAction::RefreshReferences => {
                    let mut matched = false;
                    for (index, target) in request.targets.iter().enumerate() {
                        if missing_reference(target, &referenced_hashes) {
                            planned.entry(index).or_insert_with(|| RepairStep {
                                target: index,
                                label: target.label.clone(),
                                code: IntegrityCode::BrokenReference,
                                action: RepairAction::RefreshReferences,
                            });
                            matched = true;
                        }
                    }
                    if !matched {
                        unmatched.push(finding.clone());
                    }
                }
                _ => unmatched.push(finding.clone()),
            }
        }

        // references the scanner cannot see: the row is gone entirely
        for (index, target) in request.targets.iter().enumerate() {
            if missing_reference(target, &referenced_hashes) {
                planned.entry(index).or_insert_with(|| RepairStep {
                    target: index,
                    label: target.label.clone(),
                    code: IntegrityCode::BrokenReference,
                    action: RepairAction::RefreshReferences,
                });
            }
        }

        Ok((planned.into_values().collect(), unmatched))
    }

    fn target_by_path(&self, targets: &[RepairTarget], path: &Path) -> Option<usize> {
        targets
            .iter()
            .position(|target| match self.destination(target) {
                Ok(destination) => same_path(&destination, path),
                Err(_) => false,
            })
    }

    /// Match the scanner's CAS-object finding for the same content as a layout
    /// target. Repairing the library/asset also restores this object, so counting
    /// it as unmatched would report a successful repair as partially unrepaired.
    fn target_by_object(&self, targets: &[RepairTarget], path: &Path) -> Option<usize> {
        let config = self.storage.config();
        let roots = config.ordered_roots(StorageCategory::Objects);
        let root = roots.first()?;
        targets.iter().position(|target| {
            if !matches!(
                target.expected_hash.algorithm,
                HashAlgorithm::Sha1 | HashAlgorithm::Sha256
            ) {
                return false;
            }
            object_path(&root.path, &target.expected_hash)
                .map(|candidate| same_path(&candidate, path))
                .unwrap_or(false)
        })
    }

    async fn execute_target(
        &self,
        request: &RepairRequest,
        step: &RepairStep,
        target: &RepairTarget,
        operation: OperationId,
        already_bytes: u64,
    ) -> RepairOutcome {
        let mut outcome = RepairOutcome {
            label: step.label.clone(),
            code: Some(step.code),
            action: step.action,
            status: RepairStatus::Unrepaired,
            attempts: 0,
            bytes_downloaded: 0,
            message: None,
        };

        let destination = match self.destination(target) {
            Ok(destination) => destination,
            Err(error) => {
                outcome.status = RepairStatus::Failed;
                outcome.message = Some(error.to_string());
                return outcome;
            }
        };

        let reference_ok = self.reference_present(request, target).await;
        let final_ok = self.file_matches(&destination, target).await;
        if final_ok && reference_ok {
            outcome.status = RepairStatus::AlreadyValid;
            return outcome;
        }

        if final_ok && !reference_ok {
            match self.ingest_existing(target, &destination).await {
                Ok(record_id) => {
                    self.restore_reference(request, target, &record_id).await;
                    outcome.status = RepairStatus::Repaired;
                    outcome.message = Some("reference restored from the existing file".to_owned());
                }
                Err(error) => {
                    outcome.status = RepairStatus::Failed;
                    outcome.message = Some(error.to_string());
                }
            }
            return outcome;
        }

        // the CAS may already hold these bytes even when the layout link is gone
        if target.category != StorageCategory::Objects
            && matches!(
                target.expected_hash.algorithm,
                HashAlgorithm::Sha1 | HashAlgorithm::Sha256
            )
            && let Ok(source) = self.storage.cas().path_for(&target.expected_hash).await
        {
            match self
                .storage
                .cas()
                .put_file(&source, Some(&target.expected_hash))
                .await
            {
                Ok(record) => {
                    if let Err(error) = self
                        .storage
                        .cas()
                        .link_into(&target.expected_hash, &destination, LinkPolicy::Auto)
                        .await
                    {
                        outcome.status = RepairStatus::Failed;
                        outcome.message = Some(error.to_string());
                        return outcome;
                    }
                    self.restore_reference(request, target, &record.id).await;
                    outcome.status = RepairStatus::Repaired;
                    outcome.message = Some("restored from the local content store".to_owned());
                    return outcome;
                }
                Err(error) => {
                    outcome.status = RepairStatus::Failed;
                    outcome.message = Some(error.to_string());
                    return outcome;
                }
            }
        }

        let mut last_error = None;
        for attempt in 1..=self.config.max_attempts.max(1) {
            if request.cancellation.is_cancelled() {
                outcome.status = RepairStatus::Cancelled;
                return outcome;
            }
            outcome.attempts = u32::try_from(attempt).unwrap_or(u32::MAX);
            request.emit(
                RepairPhase::Downloading,
                attempt - 1,
                self.config.max_attempts.max(1),
                already_bytes,
            );
            let (staging, _lease) =
                match self.staging_file(operation, step.target, attempt, target.expected_size) {
                    Ok(staging) => staging,
                    Err(error) => {
                        outcome.status = RepairStatus::Failed;
                        outcome.message = Some(error.to_string());
                        return outcome;
                    }
                };
            let staging_path = staging.path().to_path_buf();
            let part = part_path(&staging_path);
            let _ = tokio::fs::remove_file(&staging_path).await;
            let _ = tokio::fs::remove_file(&part).await;

            match self.download(target, &staging_path).await {
                Ok(DownloadState::Completed) => {
                    let _ = staging.refresh_size();
                }
                Ok(state) => {
                    last_error = Some(format!("transfer ended in state `{}`", state.as_str()));
                    remove_staging(&staging_path, &part).await;
                    continue;
                }
                Err(error) => {
                    last_error = Some(error.to_string());
                    remove_staging(&staging_path, &part).await;
                    continue;
                }
            }

            if self.config.verify_after_download && !self.file_matches(&staging_path, target).await
            {
                request.emit(
                    RepairPhase::Verifying,
                    attempt,
                    self.config.max_attempts,
                    already_bytes,
                );
                last_error = Some("downloaded bytes do not match the expected digest".to_owned());
                remove_staging(&staging_path, &part).await;
                continue;
            }

            match self
                .ingest_and_link(target, &staging_path, &destination)
                .await
            {
                Ok((bytes, record_id)) => {
                    outcome.bytes_downloaded = bytes;
                    outcome.status = RepairStatus::Repaired;
                    self.restore_reference(request, target, &record_id).await;
                    remove_staging(&staging_path, &part).await;
                    return outcome;
                }
                Err(error) => {
                    last_error = Some(error.to_string());
                    remove_staging(&staging_path, &part).await;
                }
            }
        }

        outcome.status = RepairStatus::Failed;
        outcome.message = last_error;
        outcome
    }

    async fn download(
        &self,
        target: &RepairTarget,
        staging: &Path,
    ) -> Result<DownloadState, DiagnosticsError> {
        let mut task = DownloadTask::new(target.url.clone(), staging.to_path_buf())
            .with_priority(self.config.priority);
        if let Some(size) = target.expected_size {
            task = task.with_expected_size(size);
        }
        match target.expected_hash.algorithm {
            HashAlgorithm::Sha1 => task = task.with_expected_sha1(target.expected_hash.hex.clone()),
            HashAlgorithm::Sha256 => {
                task = task.with_expected_sha256(target.expected_hash.hex.clone());
            }
            HashAlgorithm::Sha512 | HashAlgorithm::Md5 => {}
        }
        let id = self.downloads.enqueue(task).await?;
        let state = self.downloads.wait(&id).await?;
        Ok(state)
    }

    async fn ingest_existing(
        &self,
        target: &RepairTarget,
        source: &Path,
    ) -> Result<String, DiagnosticsError> {
        let record = self.ingest_file(target, source).await?;
        Ok(record.id)
    }

    async fn ingest_and_link(
        &self,
        target: &RepairTarget,
        staging: &Path,
        destination: &Path,
    ) -> Result<(u64, String), DiagnosticsError> {
        let bytes = tokio::fs::metadata(staging)
            .await
            .map_err(|error| DiagnosticsError::io(staging, error))?
            .len();
        let record = self.ingest_file(target, staging).await?;
        if target.category != StorageCategory::Objects {
            let link_hash = ContentHash::new(
                record
                    .hash_algorithm
                    .parse::<HashAlgorithm>()
                    .map_err(|error| {
                        DiagnosticsError::invalid("artifact row", error.to_string())
                    })?,
                &record.hash,
            )?;
            self.storage
                .cas()
                .link_into(&link_hash, destination, LinkPolicy::Auto)
                .await?;
            if self.config.verify_after_download && !self.file_matches(destination, target).await {
                return Err(DiagnosticsError::invalid(
                    "repair destination",
                    "linked file does not match the expected digest",
                ));
            }
        }
        Ok((bytes, record.id))
    }

    async fn ingest_file(
        &self,
        target: &RepairTarget,
        source: &Path,
    ) -> Result<launcher_storage::ArtifactRecord, DiagnosticsError> {
        let cas_hash = match target.expected_hash.algorithm {
            HashAlgorithm::Sha1 | HashAlgorithm::Sha256 => Some(target.expected_hash.clone()),
            HashAlgorithm::Sha512 | HashAlgorithm::Md5 => None,
        };
        Ok(self
            .storage
            .cas()
            .put_file(source, cas_hash.as_ref())
            .await?)
    }

    async fn restore_reference(
        &self,
        request: &RepairRequest,
        target: &RepairTarget,
        artifact_id: &str,
    ) {
        let Some(purpose) = &target.reference_purpose else {
            return;
        };
        if !matches!(
            target.expected_hash.algorithm,
            HashAlgorithm::Sha1 | HashAlgorithm::Sha256
        ) {
            return;
        }
        let owner = ReferenceOwner::instance(&request.integrity.instance);
        let manager = ReferenceManager::new(self.storage.database().clone());
        if let Err(error) = manager.add_reference(artifact_id, &owner, purpose).await {
            tracing::warn!(%error, label = %target.label, "could not restore artifact reference");
        }
    }

    async fn reference_present(&self, request: &RepairRequest, target: &RepairTarget) -> bool {
        let Some(purpose) = &target.reference_purpose else {
            return true;
        };
        if !matches!(
            target.expected_hash.algorithm,
            HashAlgorithm::Sha1 | HashAlgorithm::Sha256
        ) {
            return true;
        }
        let owner = ReferenceOwner::instance(&request.integrity.instance);
        let manager = ReferenceManager::new(self.storage.database().clone());
        let Ok(references) = manager.list_for_owner(&owner).await else {
            return false;
        };
        for reference in references {
            if reference.purpose != *purpose {
                continue;
            }
            if let Ok(Some(record)) = self
                .storage
                .database()
                .artifacts()
                .get(&reference.artifact_id)
                .await
                && record.hash == target.expected_hash.hex
            {
                return true;
            }
        }
        false
    }

    async fn file_matches(&self, path: &Path, target: &RepairTarget) -> bool {
        let expected = target.expected_hash.clone();
        let size = target.expected_size;
        let path = path.to_path_buf();
        let result = tokio::task::spawn_blocking(move || {
            let metadata = std::fs::symlink_metadata(&path).ok()?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Some(false);
            }
            if let Some(size) = size
                && metadata.len() != size
            {
                return Some(false);
            }
            verify_file(&path, &expected).ok()
        })
        .await;
        matches!(result, Ok(Some(true)))
    }

    fn destination(&self, target: &RepairTarget) -> Result<PathBuf, DiagnosticsError> {
        let config = self.storage.config();
        match target.category {
            StorageCategory::Objects => {
                let roots = config.ordered_roots(StorageCategory::Objects);
                let root = roots.first().ok_or_else(|| {
                    DiagnosticsError::invalid("repair target", "no objects storage root")
                })?;
                Ok(object_path(&root.path, &target.expected_hash)?)
            }
            StorageCategory::Libraries | StorageCategory::Assets => {
                let relative = target.relative.as_ref().ok_or_else(|| {
                    DiagnosticsError::invalid(
                        "repair target",
                        "libraries and assets need a relative path",
                    )
                })?;
                let roots = config.ordered_roots(target.category);
                let root = roots.first().ok_or_else(|| {
                    DiagnosticsError::invalid(
                        "repair target",
                        format!("no enabled `{}` root", target.category.as_str()),
                    )
                })?;
                let path = safe_join(&root.path, relative)?;
                self.check_user_data(&path)?;
                Ok(path)
            }
            other => Err(DiagnosticsError::invalid(
                "repair target",
                format!(
                    "category `{}` is not repairable; only libraries, assets and objects are",
                    other.as_str()
                ),
            )),
        }
    }

    fn check_user_data(&self, destination: &Path) -> Result<(), DiagnosticsError> {
        let data_root = self.storage.data_root();
        if launcher_utils::is_within(data_root.join("instances"), destination)
            || launcher_utils::is_within(data_root.join("backups"), destination)
        {
            return Err(DiagnosticsError::invalid(
                "repair destination",
                "refusing to write into instance or backup user data",
            ));
        }
        Ok(())
    }

    fn staging_file(
        &self,
        operation: OperationId,
        target: usize,
        attempt: usize,
        expected_size: Option<u64>,
    ) -> Result<(TempFileGuard, ResourceLease), DiagnosticsError> {
        let namespace = self.repair_namespace()?;
        let hint = format!("{}-{target}-{attempt}.part", operation.short());
        let file = namespace.temp_file_with_size(&hint, expected_size.unwrap_or(0))?;
        // the lease keeps a concurrent cleanup pass from deleting the file
        // while the download and CAS ingest are still using it
        let lease = file.lease()?;
        Ok((file, lease))
    }

    fn repair_namespace(&self) -> Result<CacheNamespace, DiagnosticsError> {
        let cache = self.cache.as_ref().ok_or_else(|| {
            DiagnosticsError::invalid(
                "repair staging",
                "the diagnostics cache is not available; repair cannot create staging files",
            )
        })?;
        Ok(cache.preset(CachePreset::DiagnosticsRepair)?)
    }
}

/// `<path>.part` matches what the download manager writes before commit.
fn part_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    path.with_file_name(name)
}

/// Remove a staging file and its download part; both are idempotent.
async fn remove_staging(path: &Path, part: &Path) {
    let _ = tokio::fs::remove_file(path).await;
    let _ = tokio::fs::remove_file(part).await;
}

fn status_label(status: RepairStatus) -> &'static str {
    match status {
        RepairStatus::Repaired => "repaired",
        RepairStatus::AlreadyValid => "skipped",
        RepairStatus::Unrepaired => "unrepaired",
        RepairStatus::Failed => "failed",
        RepairStatus::Cancelled => "cancelled",
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

/// Findings the UI should surface, hiding informational notes.
pub fn actionable(report: &IntegrityReport) -> Vec<&IntegrityFinding> {
    report.at_least(Severity::Warning)
}

/// True when a report still contains an error the repair could not fix.
pub fn needs_attention(report: &IntegrityReport) -> bool {
    report.has_errors()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use bytes::Bytes;
    use futures::stream;
    use launcher_db::Database;
    use launcher_download::{
        DownloadManagerConfig, HttpRequest, Transport, TransportError, http::HttpResponse,
    };
    use launcher_storage::ExpectedArtifact;
    use launcher_utils::{RetryPolicy, hash_reader};
    use std::collections::HashMap;
    use std::sync::Mutex;

    const BYTES: &[u8] = b"repair bytes";

    fn hash(bytes: &[u8]) -> ContentHash {
        let hex = hash_reader(HashAlgorithm::Sha256, bytes).expect("hash");
        ContentHash::new(HashAlgorithm::Sha256, hex).expect("content hash")
    }

    #[derive(Default)]
    struct FakeOrigin {
        payloads: Mutex<HashMap<String, Vec<u8>>>,
        requests: Mutex<HashMap<String, usize>>,
        corrupt_first: Mutex<HashMap<String, usize>>,
    }

    impl FakeOrigin {
        fn add(&self, path: &str, bytes: &[u8]) {
            lock(&self.payloads).insert(path.to_owned(), bytes.to_vec());
        }

        fn corrupt_first(&self, path: &str, count: usize) {
            lock(&self.corrupt_first).insert(path.to_owned(), count);
        }

        fn requests(&self, path: &str) -> usize {
            lock(&self.requests).get(path).copied().unwrap_or(0)
        }
    }

    #[async_trait]
    impl Transport for FakeOrigin {
        async fn get(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            let key = request.url.path().trim_start_matches('/').to_owned();
            *lock(&self.requests).entry(key.clone()).or_insert(0) += 1;
            let payload = lock(&self.payloads).get(&key).cloned();
            let Some(payload) = payload else {
                return Ok(response(404, Vec::new()));
            };
            let corrupt = {
                let mut first = lock(&self.corrupt_first);
                match first.get_mut(&key) {
                    Some(remaining) if *remaining > 0 => {
                        *remaining -= 1;
                        true
                    }
                    _ => false,
                }
            };
            let mut payload = payload;
            if corrupt && let Some(last) = payload.last_mut() {
                *last ^= 0xff;
            }
            Ok(response(200, payload))
        }
    }

    fn response(status: u16, bytes: Vec<u8>) -> HttpResponse {
        let len = bytes.len() as u64;
        HttpResponse {
            status,
            content_length: Some(len),
            content_range: None,
            retry_after: None,
            accept_ranges: false,
            body: Box::pin(stream::iter(vec![Ok::<_, TransportError>(Bytes::from(
                bytes,
            ))])),
        }
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        match mutex.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    struct Harness {
        _dir: tempfile::TempDir,
        storage: LocalStorage,
        service: IntegrityService,
        origin: Arc<FakeOrigin>,
        instance: InstanceId,
    }

    async fn harness() -> Harness {
        let dir = tempfile::tempdir().expect("tempdir");
        let database = Database::open_in_memory().expect("db");
        let storage = LocalStorage::open(dir.path().join("data"), database.clone())
            .await
            .expect("storage");
        let origin = Arc::new(FakeOrigin::default());
        let config = DownloadManagerConfig {
            global_concurrency: 2,
            per_host_concurrency: 2,
            retry: RetryPolicy::with_max_attempts(1)
                .with_base_delay(std::time::Duration::from_millis(1)),
            progress_interval: std::time::Duration::from_millis(1),
            reserve_bytes: 0,
            ..DownloadManagerConfig::default()
        };
        let downloads = DownloadManager::open_with(
            config,
            database,
            Arc::clone(&origin) as Arc<dyn Transport>,
            Some(storage.cas().clone()),
        )
        .await
        .expect("downloads");
        let service = IntegrityService::new(storage.clone(), downloads);
        let instance = InstanceId::parse("survival").expect("instance");
        Harness {
            _dir: dir,
            storage,
            service,
            origin,
            instance,
        }
    }

    fn library_target(relative: &Path, url: &str, purpose: Option<&str>) -> RepairTarget {
        let mut target = RepairTarget::new(
            "example mod",
            StorageCategory::Libraries,
            relative,
            hash(BYTES),
            url,
        )
        .with_size(BYTES.len() as u64);
        if let Some(purpose) = purpose {
            target = target.with_reference_purpose(purpose);
        }
        target
    }

    fn library_expectation(relative: &Path) -> ExpectedArtifact {
        ExpectedArtifact::new("example mod", StorageCategory::Libraries, relative)
            .with_size(BYTES.len() as u64)
            .with_hash(hash(BYTES))
    }

    fn library_path(storage: &LocalStorage, relative: &Path) -> PathBuf {
        storage
            .config()
            .ordered_roots(StorageCategory::Libraries)
            .first()
            .expect("libraries root")
            .path
            .join(relative)
    }

    #[test]
    fn cancellation_token_is_shared() {
        let token = CancellationToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        clone.cancel();
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn missing_file_is_downloaded_once_and_instance_becomes_healthy() {
        let harness = harness().await;
        let relative = PathBuf::from("com/example/mod/1.0/mod-1.0.jar");
        harness.origin.add("mod.jar", BYTES);

        let request = RepairRequest {
            integrity: IntegrityRequest {
                libraries: vec![library_expectation(&relative)],
                ..IntegrityRequest::new(harness.instance.clone())
            },
            targets: vec![library_target(
                &relative,
                "https://cdn.example.com/mod.jar",
                Some("library"),
            )],
            ..RepairRequest::new(harness.instance.clone())
        };
        let report = harness.service.repair(request).await.expect("repair");

        assert!(report.before.has_errors());
        assert!(report.after.is_healthy());
        assert!(report.resolved_everything());
        assert_eq!(report.planned, 1);
        assert_eq!(report.repaired, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(harness.origin.requests("mod.jar"), 1);
        assert_eq!(report.bytes_downloaded, BYTES.len() as u64);
        assert!(library_path(&harness.storage, &relative).is_file());

        let owner = ReferenceOwner::instance(&harness.instance);
        let references = ReferenceManager::new(harness.storage.database().clone())
            .list_for_owner(&owner)
            .await
            .expect("references");
        assert!(
            references
                .iter()
                .any(|reference| reference.purpose == "library")
        );
    }

    #[tokio::test]
    async fn valid_file_is_not_downloaded_again() {
        let harness = harness().await;
        let relative = PathBuf::from("com/example/valid/1.0/valid-1.0.jar");
        let path = library_path(&harness.storage, &relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, BYTES).expect("write valid file");

        let request = RepairRequest {
            integrity: IntegrityRequest {
                libraries: vec![library_expectation(&relative)],
                ..IntegrityRequest::new(harness.instance.clone())
            },
            targets: vec![library_target(
                &relative,
                "https://cdn.example.com/valid.jar",
                Some("library"),
            )],
            ..RepairRequest::new(harness.instance.clone())
        };
        let report = harness.service.repair(request).await.expect("repair");

        assert!(report.before.is_healthy());
        assert_eq!(report.planned, 1, "only the missing reference is planned");
        assert_eq!(report.repaired, 1);
        assert_eq!(report.bytes_downloaded, 0);
        assert_eq!(harness.origin.requests("valid.jar"), 0);
        assert!(path.is_file());
    }

    #[tokio::test]
    async fn hash_mismatch_is_retried_and_then_repaired() {
        let harness = harness().await;
        let relative = PathBuf::from("com/example/retry/1.0/retry-1.0.jar");
        harness.origin.add("retry.jar", BYTES);
        harness.origin.corrupt_first("retry.jar", 1);

        let request = RepairRequest {
            integrity: IntegrityRequest {
                libraries: vec![library_expectation(&relative)],
                ..IntegrityRequest::new(harness.instance.clone())
            },
            targets: vec![library_target(
                &relative,
                "https://cdn.example.com/retry.jar",
                None,
            )],
            ..RepairRequest::new(harness.instance.clone())
        };
        let report = harness.service.repair(request).await.expect("repair");

        assert_eq!(report.repaired, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(report.outcomes[0].attempts, 2);
        assert_eq!(harness.origin.requests("retry.jar"), 2);
        assert!(report.after.is_healthy());
    }

    #[tokio::test]
    async fn cancellation_stops_before_downloading() {
        let harness = harness().await;
        let relative = PathBuf::from("com/example/cancel/1.0/cancel-1.0.jar");
        harness.origin.add("cancel.jar", BYTES);
        let token = CancellationToken::new();
        token.cancel();

        let request = RepairRequest {
            integrity: IntegrityRequest {
                libraries: vec![library_expectation(&relative)],
                ..IntegrityRequest::new(harness.instance.clone())
            },
            targets: vec![library_target(
                &relative,
                "https://cdn.example.com/cancel.jar",
                None,
            )],
            cancellation: token,
            ..RepairRequest::new(harness.instance.clone())
        };
        let report = harness.service.repair(request).await.expect("repair");

        assert!(report.cancelled);
        assert_eq!(report.outcomes[0].status, RepairStatus::Cancelled);
        assert_eq!(harness.origin.requests("cancel.jar"), 0);
    }

    #[tokio::test]
    async fn failed_repair_leaves_no_staging_files() {
        let harness = harness().await;
        let relative = PathBuf::from("com/example/missing/1.0/missing-1.0.jar");
        let request = RepairRequest {
            integrity: IntegrityRequest {
                libraries: vec![library_expectation(&relative)],
                ..IntegrityRequest::new(harness.instance.clone())
            },
            targets: vec![library_target(
                &relative,
                "https://cdn.example.com/missing.jar",
                None,
            )],
            ..RepairRequest::new(harness.instance.clone())
        };
        let report = harness.service.repair(request).await.expect("repair");
        assert_eq!(report.failed, 1);

        let cache = harness.service.cache.as_ref().expect("cache");
        let usage = cache
            .preset(launcher_cache::CachePreset::DiagnosticsRepair)
            .expect("namespace")
            .usage()
            .expect("usage");
        assert_eq!(usage.resources, 0, "failed staging must be cleaned up");
        assert_eq!(usage.bytes, 0);
    }

    #[tokio::test]
    async fn non_system_categories_and_user_data_are_rejected() {
        let harness = harness().await;
        let backup = RepairTarget::new(
            "backup",
            StorageCategory::Backups,
            "backup.zip",
            hash(BYTES),
            "https://example.com/backup.zip",
        );
        assert!(harness.service.validate_target(&backup).is_err());

        let traversal = RepairTarget::new(
            "evil",
            StorageCategory::Libraries,
            "../../instances/survival/game/mods/evil.jar",
            hash(BYTES),
            "https://example.com/evil.jar",
        );
        assert!(harness.service.validate_target(&traversal).is_err());
    }

    #[tokio::test]
    async fn metrics_record_failures_and_repairs() {
        let harness = harness().await;
        let relative = PathBuf::from("com/example/metrics/1.0/metrics-1.0.jar");
        harness.origin.add("metrics.jar", BYTES);

        let metrics = MetricsRegistry::default();
        let service = harness.service.clone().with_metrics(metrics.clone());
        let request = RepairRequest {
            integrity: IntegrityRequest {
                libraries: vec![library_expectation(&relative)],
                ..IntegrityRequest::new(harness.instance.clone())
            },
            targets: vec![library_target(
                &relative,
                "https://cdn.example.com/metrics.jar",
                None,
            )],
            ..RepairRequest::new(harness.instance.clone())
        };
        let report = service.repair(request).await.expect("repair");
        assert_eq!(report.repaired, 1);
        assert!(
            metrics
                .counter_value(
                    crate::metrics::names::INTEGRITY_FAILURES_TOTAL,
                    &[("code", "missing_library")]
                )
                .is_some_and(|value| value >= 1)
        );
        assert_eq!(
            metrics.counter_value(
                crate::metrics::names::REPAIR_ITEMS_TOTAL,
                &[("status", "repaired")]
            ),
            Some(1)
        );
    }
}
