//! Garbage collection for shared storage.
//!
//! The collector is split on purpose. [`GarbageCollector::plan`] is a read-only
//! pass that explains every decision: referenced artifacts, active installs,
//! running instances, grace windows and retention are reported instead of being
//! silently skipped. [`GarbageCollector::apply`] re-checks every candidate under
//! an exclusive maintenance lock and a durable `gc_jobs` claim, then removes
//! the file and its database rows.
//!
//! Two rules never bend:
//!
//! - deleting an instance removes its references; it never deletes shared bytes;
//! - an artifact is deleted only when it has no references, no active owner and
//!   is older than both the grace period and the retention window.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use launcher_db::{ArtifactRecord, Database, GcJobKind, GcJobRecord, InstallationState, JobState};
use launcher_utils::{FileLock, now_unix, remove_file_retry, safe_join};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::StorageError;
use crate::maintenance::{instance_roots, lock_is_held, try_maintenance_lock};
use crate::roots::StorageConfig;
use crate::transactions::TransactionManager;

/// Why the planner kept an artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GcSkipReason {
    /// One or more owners still reference it.
    Referenced {
        /// Reference count.
        count: i64,
    },
    /// An installation is running or paused and may still register it.
    ActiveInstallation {
        /// Installation id that holds the guard.
        installation_id: String,
    },
    /// The instance has a live advisory lock.
    RunningInstance {
        /// Instance id whose lock is held.
        instance_id: String,
    },
    /// A relocation owns the root it lives under.
    ActiveRelocation {
        /// Root id being moved.
        root_id: String,
    },
    /// The artifact was created after an active transaction started.
    ActiveTransaction {
        /// Transaction id that opened the guard.
        transaction_id: String,
    },
    /// Younger than the grace period.
    GracePeriod {
        /// Seconds left before it becomes eligible.
        seconds_left: i64,
    },
    /// Kept by the retention policy as one of the newest orphans.
    RetainedNewest,
    /// The bytes are already gone; only the row could be removed.
    MissingBytes,
    /// The path is unsafe or cannot be resolved.
    InvalidPath {
        /// Why it was skipped.
        reason: String,
    },
    /// The plan hit its candidate cap.
    LimitReached,
}

impl GcSkipReason {
    /// Stable text form for reports and logs.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Referenced { .. } => "referenced",
            Self::ActiveInstallation { .. } => "active_installation",
            Self::RunningInstance { .. } => "running_instance",
            Self::ActiveRelocation { .. } => "active_relocation",
            Self::ActiveTransaction { .. } => "active_transaction",
            Self::GracePeriod { .. } => "grace_period",
            Self::RetainedNewest => "retained_newest",
            Self::MissingBytes => "missing_bytes",
            Self::InvalidPath { .. } => "invalid_path",
            Self::LimitReached => "limit_reached",
        }
    }
}

/// One artifact the planner would remove.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcCandidate {
    /// Artifact id.
    pub artifact_id: String,
    /// Hash algorithm (`sha1`/`sha256`).
    pub hash_algorithm: String,
    /// Hex digest.
    pub hash: String,
    /// Absolute file path.
    pub path: PathBuf,
    /// Recorded size.
    pub size: u64,
    /// Why it is eligible.
    pub reason: String,
    /// Seconds since its last use when the plan was made.
    pub idle_seconds: i64,
}

/// One artifact the planner kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcSkipped {
    /// Artifact id.
    pub artifact_id: String,
    /// Recorded size.
    pub size: u64,
    /// Why it was kept.
    pub reason: GcSkipReason,
}

/// Retention knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Minimum idle time before an unreferenced object may go.
    pub grace_seconds: i64,
    /// Newest unreferenced artifacts to keep as a safety buffer.
    pub keep_newest_unreferenced: usize,
    /// Hard cap on one plan.
    pub max_candidates: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            grace_seconds: 86_400,
            keep_newest_unreferenced: 0,
            max_candidates: 10_000,
        }
    }
}

/// Dry-run report produced by [`GarbageCollector::plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcPlan {
    /// Unix seconds when the plan was made.
    pub created_at: i64,
    /// Grace/retention policy used.
    pub retention: RetentionPolicy,
    /// Eligible artifacts.
    pub candidates: Vec<GcCandidate>,
    /// Artifacts that were kept, with a reason.
    pub skipped: Vec<GcSkipped>,
    /// Bytes the plan would reclaim.
    pub reclaimable_bytes: u64,
    /// Total artifacts considered.
    pub considered: u64,
    /// Active installations seen by the planner.
    pub active_installations: Vec<String>,
    /// Instances whose launch lock was held.
    pub running_instances: Vec<String>,
    /// Roots reserved by a running/pending relocation.
    pub protected_roots: Vec<String>,
}

/// Cancels a running [`GarbageCollector::apply`] between candidates.
#[derive(Debug, Clone, Default)]
pub struct GcControl {
    cancelled: Arc<AtomicBool>,
}

impl GcControl {
    /// A fresh, running control.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask apply to stop after the current candidate.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Clear the flag so the control can be reused.
    pub fn reset(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }
}

/// Outcome of one apply pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    /// Job id written to `gc_jobs`.
    pub job_id: String,
    /// Plan this run came from.
    pub planned_candidates: usize,
    /// Files actually removed.
    pub deleted: Vec<GcCandidate>,
    /// Bytes actually freed.
    pub reclaimed_bytes: u64,
    /// Candidates re-checked and skipped during apply.
    pub skipped: Vec<GcSkipped>,
    /// Whether the control stopped the pass early.
    pub cancelled: bool,
    /// Unix seconds when apply finished.
    pub finished_at: i64,
}

/// Plans and applies garbage collection.
#[derive(Debug, Clone)]
pub struct GarbageCollector {
    data_root: PathBuf,
    database: Database,
}

impl GarbageCollector {
    /// Build a collector for a data root.
    pub fn new(data_root: impl AsRef<Path>, database: Database) -> Result<Self, StorageError> {
        let data_root = std::path::absolute(data_root.as_ref())
            .map_err(|error| StorageError::io(data_root.as_ref(), error))?;
        Ok(Self {
            data_root,
            database,
        })
    }

    /// Data root this collector belongs to.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// Database handle.
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Compute a dry-run report without deleting anything.
    pub async fn plan(&self, retention: RetentionPolicy) -> Result<GcPlan, StorageError> {
        if retention.grace_seconds < 0 {
            return Err(StorageError::InvalidReference {
                reason: "grace period must not be negative".to_owned(),
            });
        }
        let _guard = try_maintenance_lock(&self.data_root, false).await?;
        let config = StorageConfig::load_or_default(&self.data_root)?;
        let now = now_unix();

        let artifacts = self.database.artifacts().list().await?;
        let reference_counts: HashMap<String, i64> = self
            .database
            .artifacts()
            .reference_counts()
            .await?
            .into_iter()
            .collect();
        let active_installations = self.active_installations().await?;
        let (running_instances, held_lock_since) = self.running_instances(&config);
        let (active_transactions, transaction_guard_since) = self.active_transactions(&config)?;
        let active_transaction_ids: BTreeSet<String> = active_transactions
            .iter()
            .map(|transaction| transaction.id.clone())
            .collect();
        let protected_roots: BTreeSet<String> = self
            .database
            .storage_migrations()
            .list_resumable()
            .await?
            .into_iter()
            .flat_map(|migration| [migration.source_root_id, migration.target_root_id])
            .collect();

        let active_installation_ids: BTreeSet<String> = active_installations
            .iter()
            .map(|installation| installation.id.clone())
            .collect();
        let mut guard_since = held_lock_since;
        guard_since = min_option(guard_since, transaction_guard_since);
        for installation in &active_installations {
            guard_since = min_option(guard_since, Some(installation.started_at));
        }
        let active_installation = active_installations.first();
        let active_transaction = active_transactions.first();

        let mut candidates = Vec::new();
        let mut skipped = Vec::new();
        let mut considered = 0u64;

        for artifact in artifacts {
            considered = considered.saturating_add(1);
            let size = u64::try_from(artifact.size.max(0)).unwrap_or(0);
            let refs = reference_counts.get(&artifact.id).copied().unwrap_or(0);
            if refs > 0 {
                skipped.push(GcSkipped {
                    artifact_id: artifact.id,
                    size,
                    reason: GcSkipReason::Referenced { count: refs },
                });
                continue;
            }
            if let Some(root_id) = artifact
                .storage_root_id
                .as_ref()
                .filter(|root| protected_roots.contains(*root))
            {
                skipped.push(GcSkipped {
                    artifact_id: artifact.id,
                    size,
                    reason: GcSkipReason::ActiveRelocation {
                        root_id: root_id.clone(),
                    },
                });
                continue;
            }
            if let Some(since) = guard_since
                && artifact.created_at >= since
            {
                let reason = if let Some(id) = active_transaction.filter(|_| {
                    transaction_guard_since.is_some_and(|since| artifact.created_at >= since)
                }) {
                    GcSkipReason::ActiveTransaction {
                        transaction_id: id.id.clone(),
                    }
                } else if let Some(installation) = active_installation {
                    GcSkipReason::ActiveInstallation {
                        installation_id: installation.id.clone(),
                    }
                } else {
                    // a launch lock only guards referenced bytes, but a fresh
                    // unreferenced object could be an in-flight registration
                    GcSkipReason::ActiveTransaction {
                        transaction_id: active_transaction_ids
                            .first()
                            .cloned()
                            .unwrap_or_else(|| "unknown".to_owned()),
                    }
                };
                skipped.push(GcSkipped {
                    artifact_id: artifact.id,
                    size,
                    reason,
                });
                continue;
            }

            let last_used = artifact
                .last_accessed_at
                .unwrap_or(artifact.created_at)
                .max(artifact.created_at);
            let idle = now.saturating_sub(last_used);
            if idle < retention.grace_seconds {
                skipped.push(GcSkipped {
                    artifact_id: artifact.id,
                    size,
                    reason: GcSkipReason::GracePeriod {
                        seconds_left: retention.grace_seconds.saturating_sub(idle),
                    },
                });
                continue;
            }

            let path = match resolve_artifact(&config, &artifact) {
                Ok(path) => path,
                Err(error) => {
                    skipped.push(GcSkipped {
                        artifact_id: artifact.id,
                        size,
                        reason: GcSkipReason::InvalidPath {
                            reason: error.to_string(),
                        },
                    });
                    continue;
                }
            };
            if !path.is_file() {
                skipped.push(GcSkipped {
                    artifact_id: artifact.id,
                    size,
                    reason: GcSkipReason::MissingBytes,
                });
                continue;
            }

            candidates.push(GcCandidate {
                artifact_id: artifact.id,
                hash_algorithm: artifact.hash_algorithm,
                hash: artifact.hash,
                path,
                size,
                reason: "unreferenced and past grace".to_owned(),
                idle_seconds: idle,
            });
        }

        // keep the newest N orphans as a safety buffer
        if retention.keep_newest_unreferenced > 0 && !candidates.is_empty() {
            candidates.sort_by(|left, right| {
                left.idle_seconds
                    .cmp(&right.idle_seconds)
                    .then_with(|| left.artifact_id.cmp(&right.artifact_id))
            });
            let keep = retention.keep_newest_unreferenced.min(candidates.len());
            let retained: Vec<GcCandidate> = candidates.drain(..keep).collect();
            for candidate in retained {
                skipped.push(GcSkipped {
                    artifact_id: candidate.artifact_id,
                    size: candidate.size,
                    reason: GcSkipReason::RetainedNewest,
                });
            }
        }

        candidates.sort_by(|left, right| {
            left.artifact_id
                .cmp(&right.artifact_id)
                .then_with(|| left.path.cmp(&right.path))
        });
        if candidates.len() > retention.max_candidates {
            let overflow: Vec<GcCandidate> = candidates.drain(retention.max_candidates..).collect();
            for candidate in overflow {
                skipped.push(GcSkipped {
                    artifact_id: candidate.artifact_id,
                    size: candidate.size,
                    reason: GcSkipReason::LimitReached,
                });
            }
        }

        let reclaimable_bytes = candidates.iter().fold(0u64, |total, candidate| {
            total.saturating_add(candidate.size)
        });

        Ok(GcPlan {
            created_at: now,
            retention,
            candidates,
            skipped,
            reclaimable_bytes,
            considered,
            active_installations: active_installation_ids.into_iter().collect(),
            running_instances: running_instances.into_iter().collect(),
            protected_roots: protected_roots.into_iter().collect(),
        })
    }

    /// Apply a plan. Every candidate is re-checked before its bytes are removed.
    pub async fn apply(
        &self,
        plan: &GcPlan,
        control: &GcControl,
    ) -> Result<GcReport, StorageError> {
        let _guard = try_maintenance_lock(&self.data_root, true).await?;
        let now = now_unix();
        let job_id = Uuid::new_v4().to_string();
        let record = GcJobRecord {
            id: job_id.clone(),
            kind: GcJobKind::Artifacts,
            state: JobState::Running,
            dry_run: false,
            grace_seconds: plan.retention.grace_seconds,
            candidate_count: i64::try_from(plan.candidates.len()).unwrap_or(i64::MAX),
            deleted_count: 0,
            reclaimed_bytes: 0,
            report_json: None,
            created_at: now,
            started_at: Some(now),
            finished_at: None,
            error: None,
        };
        self.database
            .gc_jobs()
            .insert(&record)
            .await
            .map_err(|error| {
                if error.is_unique_violation() {
                    StorageError::Locked {
                        resource: "gc_jobs".to_owned(),
                        reason: "another garbage collection is already running".to_owned(),
                    }
                } else {
                    StorageError::Database(error)
                }
            })?;

        let outcome: Result<GcReport, StorageError> = async {
            let config = StorageConfig::load_or_default(&self.data_root)?;
            let (running_instances, held_lock_since) = self.running_instances(&config);
            let (active_transactions, transaction_guard_since) =
                self.active_transactions(&config)?;
            let active_installations = self.active_installations().await?;
            let protected_roots: BTreeSet<String> = self
                .database
                .storage_migrations()
                .list_resumable()
                .await?
                .into_iter()
                .flat_map(|migration| [migration.source_root_id, migration.target_root_id])
                .collect();
            let active_transaction_ids: BTreeSet<String> = active_transactions
                .iter()
                .map(|transaction| transaction.id.clone())
                .collect();
            let mut guard_since = held_lock_since;
            guard_since = min_option(guard_since, transaction_guard_since);
            for installation in &active_installations {
                guard_since = min_option(guard_since, Some(installation.started_at));
            }

            let mut deleted = Vec::new();
            let mut skipped = Vec::new();
            let mut reclaimed = 0u64;
            let mut cancelled = false;

            for candidate in &plan.candidates {
                if control.is_cancelled() {
                    cancelled = true;
                    break;
                }
                let Some(record) = self
                    .database
                    .artifacts()
                    .get(&candidate.artifact_id)
                    .await?
                else {
                    skipped.push(GcSkipped {
                        artifact_id: candidate.artifact_id.clone(),
                        size: candidate.size,
                        reason: GcSkipReason::MissingBytes,
                    });
                    continue;
                };
                let refs = self
                    .database
                    .artifacts()
                    .reference_count(&record.id)
                    .await?;
                if refs > 0 {
                    skipped.push(GcSkipped {
                        artifact_id: record.id,
                        size: candidate.size,
                        reason: GcSkipReason::Referenced { count: refs },
                    });
                    continue;
                }
                if let Some(root_id) = record
                    .storage_root_id
                    .as_ref()
                    .filter(|root| protected_roots.contains(*root))
                {
                    skipped.push(GcSkipped {
                        artifact_id: record.id,
                        size: candidate.size,
                        reason: GcSkipReason::ActiveRelocation {
                            root_id: root_id.clone(),
                        },
                    });
                    continue;
                }
                let active_transaction = active_transactions.iter().find(|transaction| {
                    record.created_at >= transaction.created_at
                        && active_transaction_ids.contains(&transaction.id)
                });
                if guard_since.is_some_and(|since| record.created_at >= since) {
                    let reason = if let Some(transaction) = active_transaction {
                        GcSkipReason::ActiveTransaction {
                            transaction_id: transaction.id.clone(),
                        }
                    } else if let Some(installation) = active_installations.first() {
                        GcSkipReason::ActiveInstallation {
                            installation_id: installation.id.clone(),
                        }
                    } else if let Some(instance) = running_instances.iter().next() {
                        GcSkipReason::RunningInstance {
                            instance_id: instance.clone(),
                        }
                    } else {
                        GcSkipReason::ActiveTransaction {
                            transaction_id: "unknown".to_owned(),
                        }
                    };
                    skipped.push(GcSkipped {
                        artifact_id: record.id,
                        size: candidate.size,
                        reason,
                    });
                    continue;
                }

                let last_used = record
                    .last_accessed_at
                    .unwrap_or(record.created_at)
                    .max(record.created_at);
                let idle = now.saturating_sub(last_used);
                if idle < plan.retention.grace_seconds {
                    skipped.push(GcSkipped {
                        artifact_id: record.id,
                        size: candidate.size,
                        reason: GcSkipReason::GracePeriod {
                            seconds_left: plan.retention.grace_seconds.saturating_sub(idle),
                        },
                    });
                    continue;
                }

                let path = match resolve_artifact(&config, &record) {
                    Ok(path) => path,
                    Err(error) => {
                        skipped.push(GcSkipped {
                            artifact_id: record.id,
                            size: candidate.size,
                            reason: GcSkipReason::InvalidPath {
                                reason: error.to_string(),
                            },
                        });
                        continue;
                    }
                };
                if !path.is_file() {
                    skipped.push(GcSkipped {
                        artifact_id: record.id,
                        size: candidate.size,
                        reason: GcSkipReason::MissingBytes,
                    });
                    continue;
                }

                remove_file_retry(&path)?;
                let removed = self.database.artifacts().delete(&record.id).await?;
                if removed {
                    reclaimed = reclaimed.saturating_add(candidate.size);
                    tracing::info!(
                        artifact = %record.id,
                        hash = %format!("{}:{}", record.hash_algorithm, record.hash),
                        path = %path.display(),
                        bytes = candidate.size,
                        "garbage collector removed an unreferenced object"
                    );
                    deleted.push(candidate.clone());
                } else {
                    skipped.push(GcSkipped {
                        artifact_id: record.id,
                        size: candidate.size,
                        reason: GcSkipReason::MissingBytes,
                    });
                }
            }

            let finished_at = now_unix();
            let report = GcReport {
                job_id: job_id.clone(),
                planned_candidates: plan.candidates.len(),
                deleted,
                reclaimed_bytes: reclaimed,
                skipped,
                cancelled,
                finished_at,
            };
            let report_json =
                serde_json::to_string(&report).map_err(|error| StorageError::Corrupt {
                    path: PathBuf::from("gc_report"),
                    reason: error.to_string(),
                })?;
            let deleted_count = i64::try_from(report.deleted.len()).unwrap_or(i64::MAX);
            let reclaimed_i64 = i64::try_from(reclaimed).unwrap_or(i64::MAX);
            if cancelled {
                self.mark_cancelled(
                    &job_id,
                    finished_at,
                    deleted_count,
                    reclaimed_i64,
                    &report_json,
                )
                .await?;
            } else {
                self.database
                    .gc_jobs()
                    .complete(
                        &job_id,
                        finished_at,
                        i64::try_from(plan.candidates.len()).unwrap_or(i64::MAX),
                        deleted_count,
                        reclaimed_i64,
                        Some(&report_json),
                    )
                    .await?;
            }
            Ok(report)
        }
        .await;
        if let Err(error) = &outcome {
            let _ = self
                .database
                .gc_jobs()
                .fail(&job_id, now_unix(), &error.to_string())
                .await;
        }
        outcome
    }

    /// Mark jobs left in `running` by a dead process as failed.
    ///
    /// Call this at startup. The caller must hold the maintenance lock or be
    /// sure that no apply is running; the collector takes the exclusive lock
    /// itself and only reports a job as interrupted when the lock was free.
    pub async fn recover_interrupted(
        &self,
        stale_after_seconds: i64,
    ) -> Result<usize, StorageError> {
        let _guard = try_maintenance_lock(&self.data_root, true).await?;
        let now = now_unix();
        let running = self
            .database
            .gc_jobs()
            .list_by_state(JobState::Running)
            .await?;
        let mut recovered = 0usize;
        for job in running {
            let started = job.started_at.unwrap_or(job.created_at);
            if now.saturating_sub(started) >= stale_after_seconds {
                self.database
                    .gc_jobs()
                    .fail(&job.id, now, "garbage collection was interrupted")
                    .await?;
                recovered += 1;
            }
        }
        Ok(recovered)
    }

    async fn active_installations(&self) -> Result<Vec<ActiveInstallation>, StorageError> {
        let mut out = Vec::new();
        for installation in self.database.installations().list_active().await? {
            out.push(ActiveInstallation {
                id: installation.id,
                started_at: installation.started_at.unwrap_or(installation.created_at),
            });
        }
        for head in self.database.instance_installations().list_active().await? {
            if matches!(
                head.status,
                InstallationState::Running | InstallationState::Paused
            ) {
                out.push(ActiveInstallation {
                    id: head.instance_id,
                    started_at: head.updated_at,
                });
            }
        }
        out.sort_by_key(|left| left.started_at);
        Ok(out)
    }

    fn running_instances(&self, config: &StorageConfig) -> (BTreeSet<String>, Option<i64>) {
        let mut out = BTreeSet::new();
        let mut oldest = None;
        for root in instance_roots(config) {
            let locks = root.join(crate::maintenance::LOCKS_DIR);
            let Ok(entries) = std::fs::read_dir(&locks) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(id) = name.strip_suffix(".lock") else {
                    continue;
                };
                if lock_is_held(&path) {
                    out.insert(id.to_owned());
                    if let Ok(metadata) = entry.metadata()
                        && let Ok(modified) = metadata.modified()
                        && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
                    {
                        oldest = min_option(oldest, Some(duration.as_secs() as i64));
                    }
                }
            }
        }
        (out, oldest)
    }

    fn active_transactions(
        &self,
        config: &StorageConfig,
    ) -> Result<(Vec<crate::transactions::ActiveTransaction>, Option<i64>), StorageError> {
        let manager = TransactionManager::new(self.database.clone());
        let mut out = Vec::new();
        for root in instance_roots(config) {
            out.extend(manager.active(root)?);
        }
        out.sort_by_key(|left| left.created_at);
        let oldest = out.first().map(|transaction| transaction.created_at);
        Ok((out, oldest))
    }

    async fn mark_cancelled(
        &self,
        job_id: &str,
        now: i64,
        deleted_count: i64,
        reclaimed_bytes: i64,
        report_json: &str,
    ) -> Result<(), StorageError> {
        let job_id = job_id.to_owned();
        let report_json = report_json.to_owned();
        self.database
            .call(move |conn| {
                conn.execute(
                    "UPDATE gc_jobs SET state = 'cancelled', finished_at = ?2, deleted_count = ?3, reclaimed_bytes = ?4, report_json = ?5, error = NULL WHERE id = ?1",
                    (job_id, now, deleted_count, reclaimed_bytes, report_json),
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct ActiveInstallation {
    id: String,
    started_at: i64,
}

fn min_option(current: Option<i64>, candidate: Option<i64>) -> Option<i64> {
    match (current, candidate) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn resolve_artifact(
    config: &StorageConfig,
    record: &ArtifactRecord,
) -> Result<PathBuf, StorageError> {
    let Some(root_id) = &record.storage_root_id else {
        return Err(StorageError::InvalidPath {
            path: record.storage_path.clone(),
            reason: "artifact has no storage root".to_owned(),
        });
    };
    let root = config
        .root_by_id(root_id)
        .ok_or_else(|| StorageError::RootNotFound {
            root: root_id.clone(),
        })?;
    safe_join(&root.path, Path::new(&record.storage_path)).map_err(|error| {
        StorageError::InvalidPath {
            path: record.storage_path.clone(),
            reason: error.to_string(),
        }
    })
}

/// A lock guard used by tests and callers that need to prove exclusion.
pub fn hold_maintenance_lock(data_root: impl AsRef<Path>) -> Result<FileLock, StorageError> {
    FileLock::acquire_exclusive(crate::maintenance::maintenance_lock_path(data_root))
        .map_err(StorageError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_db::{ArtifactRecord, VerificationStatus};
    use launcher_utils::HashAlgorithm;

    const SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn artifact(id: &str, hash: &str, size: i64, created_at: i64) -> ArtifactRecord {
        ArtifactRecord {
            id: id.to_owned(),
            hash_algorithm: "sha256".to_owned(),
            hash: hash.to_owned(),
            size,
            storage_root_id: Some("default-objects".to_owned()),
            storage_path: format!("sha256/ba/{hash}"),
            verification_status: VerificationStatus::Verified,
            verified_at: Some(created_at),
            created_at,
            last_accessed_at: None,
        }
    }

    async fn fixture() -> (tempfile::TempDir, Database, GarbageCollector, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_root = dir.path().join("data");
        let config = StorageConfig::default_layout(&data_root).expect("config");
        config.save(&data_root).expect("save");
        let objects = data_root.join("storage/objects");
        std::fs::create_dir_all(objects.join("sha256/ba")).expect("objects");
        let db = Database::open_in_memory().expect("db");
        for root in &config.roots {
            db.storage_roots()
                .upsert(&root.to_record(now_unix()))
                .await
                .expect("root row");
        }
        let collector = GarbageCollector::new(&data_root, db.clone()).expect("gc");
        (dir, db, collector, data_root)
    }

    fn write_object(root: &Path, hash: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join("storage/objects/sha256/ba").join(hash);
        std::fs::write(&path, bytes).expect("write");
        path
    }

    #[tokio::test]
    async fn keeps_referenced_and_young_and_removes_only_safe_objects() {
        let (_dir, db, collector, data_root) = fixture().await;
        let now = now_unix();
        let old = now - 10_000;
        let hash_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let hash_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let hash_c = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let path_a = write_object(&data_root, hash_a, b"a");
        let path_b = write_object(&data_root, hash_b, b"bb");
        let path_c = write_object(&data_root, hash_c, b"ccc");
        db.artifacts()
            .insert(&artifact("a", hash_a, 1, old))
            .await
            .expect("a");
        db.artifacts()
            .insert(&artifact("b", hash_b, 2, old))
            .await
            .expect("b");
        db.artifacts()
            .insert(&artifact("c", hash_c, 3, now))
            .await
            .expect("c");
        db.artifact_references()
            .add("a", "instance", "survival", "library")
            .await
            .expect("ref");

        let plan = collector
            .plan(RetentionPolicy {
                grace_seconds: 3_600,
                keep_newest_unreferenced: 0,
                max_candidates: 100,
            })
            .await
            .expect("plan");
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].artifact_id, "b");
        assert!(plan.skipped.iter().any(|skip| {
            skip.artifact_id == "a" && matches!(skip.reason, GcSkipReason::Referenced { .. })
        }));
        assert!(path_a.exists() && path_b.exists() && path_c.exists());

        let report = collector
            .apply(&plan, &GcControl::new())
            .await
            .expect("apply");
        assert_eq!(report.deleted.len(), 1);
        assert!(!path_b.exists());
        assert!(path_a.exists() && path_c.exists());
        assert!(db.artifacts().get("b").await.expect("get").is_none());

        let again = collector
            .plan(RetentionPolicy {
                grace_seconds: 3_600,
                ..RetentionPolicy::default()
            })
            .await
            .expect("plan again");
        assert!(again.candidates.is_empty());
    }

    #[tokio::test]
    async fn retention_keeps_newest_orphans() {
        let (_dir, db, collector, data_root) = fixture().await;
        let now = now_unix();
        let old = now - 10_000;
        for (id, hash) in [("one", "d".repeat(64)), ("two", "e".repeat(64))] {
            write_object(&data_root, &hash, id.as_bytes());
            db.artifacts()
                .insert(&artifact(id, &hash, id.len() as i64, old))
                .await
                .expect("insert");
        }
        let plan = collector
            .plan(RetentionPolicy {
                grace_seconds: 10,
                keep_newest_unreferenced: 1,
                max_candidates: 10,
            })
            .await
            .expect("plan");
        assert_eq!(plan.candidates.len(), 1);
        assert!(
            plan.skipped
                .iter()
                .any(|skip| skip.reason == GcSkipReason::RetainedNewest)
        );
    }

    #[tokio::test]
    async fn retention_keeps_the_most_recently_used_orphan() {
        let (_dir, db, collector, data_root) = fixture().await;
        let now = now_unix();
        let older = now - 10_000;
        let newer = now - 100;
        for (id, hash, created) in [
            ("older", "f".repeat(64), older),
            ("newer", "1".repeat(64), newer),
        ] {
            write_object(&data_root, &hash, id.as_bytes());
            db.artifacts()
                .insert(&artifact(id, &hash, id.len() as i64, created))
                .await
                .expect("insert");
        }
        let plan = collector
            .plan(RetentionPolicy {
                grace_seconds: 10,
                keep_newest_unreferenced: 1,
                max_candidates: 10,
            })
            .await
            .expect("plan");
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].artifact_id, "older");
        assert!(plan.skipped.iter().any(|skip| {
            skip.artifact_id == "newer" && skip.reason == GcSkipReason::RetainedNewest
        }));
    }

    #[tokio::test]
    async fn active_install_guards_fresh_unreferenced_objects() {
        let (_dir, db, collector, data_root) = fixture().await;
        let now = now_unix();
        db.installations()
            .insert(&launcher_db::InstallationRecord {
                id: "install-1".to_owned(),
                instance_id: None,
                kind: "vanilla".to_owned(),
                game_version: "1.21.1".to_owned(),
                loader_id: None,
                loader_version: None,
                state: launcher_db::InstallationState::Running,
                generation: 1,
                plan_json: None,
                staging_path: None,
                created_at: now,
                updated_at: now,
                started_at: Some(now),
                finished_at: None,
                error: None,
            })
            .await
            .expect("installation");
        let hash = "f".repeat(64);
        write_object(&data_root, &hash, b"fresh");
        db.artifacts()
            .insert(&artifact("fresh", &hash, 5, now))
            .await
            .expect("artifact");

        let plan = collector
            .plan(RetentionPolicy {
                grace_seconds: 10,
                ..RetentionPolicy::default()
            })
            .await
            .expect("plan");
        assert!(plan.candidates.is_empty());
        assert!(
            plan.skipped
                .iter()
                .any(|skip| matches!(skip.reason, GcSkipReason::ActiveInstallation { .. }))
        );
    }

    #[tokio::test]
    async fn cancellation_stops_apply_without_deleting_the_current_candidate() {
        let (_dir, db, collector, data_root) = fixture().await;
        let now = now_unix();
        let hash = "1".repeat(64);
        write_object(&data_root, &hash, b"x");
        db.artifacts()
            .insert(&artifact("one", &hash, 1, now - 10_000))
            .await
            .expect("artifact");
        let plan = collector
            .plan(RetentionPolicy {
                grace_seconds: 10,
                ..RetentionPolicy::default()
            })
            .await
            .expect("plan");
        let control = GcControl::new();
        control.cancel();
        let report = collector.apply(&plan, &control).await.expect("apply");
        assert!(report.cancelled);
        assert!(report.deleted.is_empty());
        assert!(db.artifacts().get("one").await.expect("get").is_some());
    }

    #[tokio::test]
    async fn running_instance_lock_is_reported_and_kept() {
        let (_dir, db, collector, data_root) = fixture().await;
        let lock_dir = data_root.join("instances/.locks");
        std::fs::create_dir_all(&lock_dir).expect("locks");
        let guard = launcher_utils::FileLock::acquire_exclusive(lock_dir.join("runner.lock"))
            .expect("lock");
        let hash = "9".repeat(64);
        write_object(&data_root, &hash, b"running");
        let now = now_unix();
        db.artifacts()
            .insert(&artifact("running", &hash, 7, now - 10_000))
            .await
            .expect("artifact");
        db.artifact_references()
            .add("running", "instance", "runner", "client")
            .await
            .expect("ref");
        let plan = collector
            .plan(RetentionPolicy {
                grace_seconds: 10,
                ..RetentionPolicy::default()
            })
            .await
            .expect("plan");
        assert!(plan.running_instances.contains(&"runner".to_owned()));
        assert!(plan.candidates.is_empty());
        drop(guard);
    }

    #[tokio::test]
    async fn hostile_storage_path_is_skipped() {
        let (_dir, db, collector, _data_root) = fixture().await;
        let now = now_unix();
        let mut bad = artifact("bad", &"8".repeat(64), 1, now - 10_000);
        bad.storage_path = "../escape".to_owned();
        db.artifacts().insert(&bad).await.expect("artifact");
        let plan = collector
            .plan(RetentionPolicy {
                grace_seconds: 10,
                ..RetentionPolicy::default()
            })
            .await
            .expect("plan");
        assert!(plan.candidates.is_empty());
        assert!(
            plan.skipped
                .iter()
                .any(|skip| matches!(skip.reason, GcSkipReason::InvalidPath { .. }))
        );
    }

    #[tokio::test]
    async fn concurrent_apply_is_rejected() {
        let (_dir, _db, collector, data_root) = fixture().await;
        let guard = hold_maintenance_lock(&data_root).expect("lock");
        let plan = GcPlan {
            created_at: now_unix(),
            retention: RetentionPolicy::default(),
            candidates: Vec::new(),
            skipped: Vec::new(),
            reclaimable_bytes: 0,
            considered: 0,
            active_installations: Vec::new(),
            running_instances: Vec::new(),
            protected_roots: Vec::new(),
        };
        let error = collector
            .apply(&plan, &GcControl::new())
            .await
            .expect_err("locked");
        assert!(matches!(error, StorageError::Locked { .. }));
        drop(guard);
    }

    #[test]
    fn hash_constant_is_sha256_sized() {
        assert_eq!(HashAlgorithm::Sha256.as_str(), "sha256");
        assert_eq!(SHA256.len(), 64);
    }
}
