//! Storage roots, garbage collection, integrity, relocation, backups and archives.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use launcher_backup::{
    BackupObserver, BackupPhase, BackupProgress, BackupRequest, BackupScope, BackupSummary,
    ExportMode, ExportRequest, ImportRequest, RestoreDestination, RetentionPolicy,
};
use launcher_core::{InstanceId, InstanceManifest, LoaderId};
use launcher_db::{InstanceRecord, StorageCategory};
use launcher_diagnostics::integrity::RepairRequest;
use launcher_install::CancelToken;
use launcher_storage::{
    GarbageCollector, GcControl, GcPlan, GcReport, IntegrityReport, RelocationEvent,
    RelocationObserver, RelocationPlan, RelocationRequest, RetentionPolicy as GcRetention,
    RootHealth, StorageManager, StorageRoot,
};
use launcher_utils::{OperationId, format_timestamp, now_unix};
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ApiErrorCode};
use crate::events::{LauncherEvent, MaintenancePhase, ProgressThrottle};
use crate::launcher::Launcher;

/// One configured root plus its live health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageRootInfo {
    /// Root id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Absolute path.
    pub path: PathBuf,
    /// Category it serves.
    pub category: StorageCategory,
    /// Lower wins.
    pub priority: i64,
    /// Whether resolution may use it.
    pub enabled: bool,
    /// Directory exists.
    pub exists: bool,
    /// Writable probe succeeded.
    pub writable: bool,
    /// Free bytes, when the filesystem reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_bytes: Option<u64>,
    /// Why it is unusable, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl StorageRootInfo {
    fn from_root(root: &StorageRoot, health: &RootHealth) -> Self {
        Self {
            id: root.id.clone(),
            name: root.name.clone(),
            path: root.path.clone(),
            category: root.category,
            priority: root.priority,
            enabled: root.enabled,
            exists: health.exists,
            writable: health.writable,
            available_bytes: health.available_space,
            error: health.error.clone(),
        }
    }
}

/// Add a root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddStorageRootRequest {
    /// Stable id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Absolute path.
    pub path: PathBuf,
    /// Category to serve.
    pub category: StorageCategory,
    /// Priority; lower wins.
    pub priority: i64,
}

/// Update the mutable parts of a root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStorageRootRequest {
    /// Root id.
    pub id: String,
    /// Enable or disable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// New priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
}

/// Request a relocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelocateRequest {
    /// Root being moved.
    pub source_root_id: String,
    /// Root id that will serve the target.
    pub target_root_id: String,
    /// Absolute new path.
    pub target_path: PathBuf,
}

impl From<RelocateRequest> for RelocationRequest {
    fn from(value: RelocateRequest) -> Self {
        Self {
            source_root_id: value.source_root_id,
            target_root_id: value.target_root_id,
            target_path: value.target_path,
        }
    }
}

/// Result of a relocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelocationOutcome {
    /// Migration row id.
    pub migration_id: String,
    /// Source root.
    pub source_root_id: String,
    /// Target root.
    pub target_root_id: String,
    /// New path.
    pub target_path: PathBuf,
    /// Files copied.
    pub files: u64,
    /// Bytes copied.
    pub bytes: u64,
    /// Cleanup problem, when the old tree was left behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_cleanup_error: Option<String>,
}

/// Create a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateBackupRequest {
    /// Instance to archive.
    pub instance_id: String,
    /// Capture scope.
    #[serde(default)]
    pub scope: BackupScope,
    /// Replace an existing destination.
    #[serde(default)]
    pub overwrite: bool,
}

/// One backup row for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupInfo {
    /// Backup id.
    pub id: String,
    /// Source instance, when the row still exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Kind (`full`, `game_data`, ...).
    pub kind: String,
    /// Job state.
    pub state: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Archive path.
    pub path: PathBuf,
    /// Compressed size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Payload file count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count: Option<u64>,
}

impl From<BackupSummary> for BackupInfo {
    fn from(value: BackupSummary) -> Self {
        Self {
            id: value.id,
            instance_id: value.instance_id,
            kind: value.kind.as_str().to_owned(),
            state: value.state.as_str().to_owned(),
            created_at: value.created_at,
            path: value.path,
            size_bytes: value.size_bytes,
            file_count: value.file_count,
        }
    }
}

/// Where a restore lands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreTarget {
    /// Create a new instance.
    NewInstance {
        /// New instance id.
        id: String,
        /// Optional display name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Replace an existing instance directory.
    ReplaceInstance {
        /// Existing instance id.
        instance_id: String,
    },
}

/// Restore one backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreBackupRequest {
    /// Backup id.
    pub backup_id: String,
    /// Destination.
    pub target: RestoreTarget,
}

/// Result of a restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreOutcome {
    /// Final instance directory.
    pub destination: PathBuf,
    /// Manifest that was written.
    pub manifest: InstanceManifest,
    /// Files written.
    pub files: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Rollback snapshot, when an existing instance was replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback: Option<PathBuf>,
}

/// Apply a retention policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupRetentionRequest {
    /// Restrict to one instance, or every instance when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Newest backups kept per instance.
    pub keep_latest: usize,
    /// Maximum age, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_seconds: Option<i64>,
    /// Backup ids that must never be deleted.
    #[serde(default)]
    pub protected: Vec<String>,
}

/// Export one instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportInstanceRequest {
    /// Instance to export.
    pub instance_id: String,
    /// Final archive path.
    pub destination: PathBuf,
    /// Self-contained or portable.
    pub mode: ExportMode,
    /// Replace an existing file.
    #[serde(default)]
    pub overwrite: bool,
}

/// Result of an export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOutcome {
    /// Archive path.
    pub path: PathBuf,
    /// Loss entries, when the mode omits files.
    pub loss: Vec<ExportLossInfo>,
    /// Omitted artifacts referenced by hash.
    pub artifacts: usize,
    /// Embedded files.
    pub files: usize,
}

/// One export loss row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportLossInfo {
    /// Instance-relative path.
    pub path: String,
    /// Reason.
    pub reason: String,
}

/// Import an archive, instance directory or game directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportInstanceRequest {
    /// Source file or directory.
    pub source: PathBuf,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional explicit id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Game version for a plain game directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_version: Option<String>,
    /// Loader for a plain game directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<launcher_core::LoaderSpec>,
    /// Java major for a plain game directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java_major: Option<u16>,
}

/// Result of an import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportOutcome {
    /// Detected source kind.
    pub source_kind: String,
    /// Manifest of the new instance.
    pub instance: InstanceManifest,
    /// Final instance directory.
    pub root: PathBuf,
    /// Files copied.
    pub files_imported: u64,
    /// Bytes copied.
    pub bytes_imported: u64,
    /// Files copied but not classified.
    pub unknown_files: Vec<String>,
    /// Excluded files with a reason.
    pub excluded: Vec<ImportExclusionInfo>,
    /// Portable-export artifacts referenced but not shipped.
    pub omitted_artifacts: usize,
}

/// One excluded import row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportExclusionInfo {
    /// Source-relative path.
    pub path: String,
    /// Reason.
    pub reason: String,
}

impl Launcher {
    /// Every configured root with live health.
    pub async fn storage_roots(&self) -> Result<Vec<StorageRootInfo>, ApiError> {
        let health = self.inner.storage.health_check().await?;
        let by_id: std::collections::HashMap<_, _> = health
            .into_iter()
            .map(|entry| (entry.root_id.clone(), entry))
            .collect();
        Ok(self
            .inner
            .storage
            .roots()
            .into_iter()
            .map(|root| {
                let health = by_id
                    .get(&root.id)
                    .cloned()
                    .unwrap_or_else(|| RootHealth::probe(&root));
                StorageRootInfo::from_root(&root, &health)
            })
            .collect())
    }

    /// Add a root.
    pub async fn add_storage_root(
        &self,
        request: AddStorageRootRequest,
    ) -> Result<StorageRootInfo, ApiError> {
        let root = StorageRoot::new(
            request.id,
            request.name,
            request.path,
            request.category,
            request.priority,
        )?;
        self.inner.storage.add_root(root.clone()).await?;
        Ok(StorageRootInfo::from_root(&root, &RootHealth::probe(&root)))
    }

    /// Update enabled/priority. Path changes go through relocation.
    pub async fn update_storage_root(
        &self,
        request: UpdateStorageRootRequest,
    ) -> Result<StorageRootInfo, ApiError> {
        if request.enabled.is_none() && request.priority.is_none() {
            return Err(ApiError::invalid("nothing to update"));
        }
        if let Some(enabled) = request.enabled {
            self.inner
                .storage
                .set_root_enabled(&request.id, enabled)
                .await?;
        }
        if let Some(priority) = request.priority {
            self.inner
                .storage
                .set_root_priority(&request.id, priority)
                .await?;
        }
        let root = self
            .inner
            .storage
            .roots()
            .into_iter()
            .find(|root| root.id == request.id)
            .ok_or_else(|| ApiError::not_found(format!("storage root `{}`", request.id)))?;
        Ok(StorageRootInfo::from_root(&root, &RootHealth::probe(&root)))
    }

    /// Enable or disable one root without touching its path or priority.
    pub async fn set_storage_root_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<StorageRootInfo, ApiError> {
        self.update_storage_root(UpdateStorageRootRequest {
            id: id.to_owned(),
            enabled: Some(enabled),
            priority: None,
        })
        .await
    }

    /// Disable a root without deleting artifact rows.
    pub async fn remove_storage_root(&self, id: &str) -> Result<StorageRoot, ApiError> {
        Ok(self.inner.storage.remove_root(id).await?)
    }

    /// Dry-run garbage collection.
    pub async fn gc_plan(&self, retention: GcRetention) -> Result<GcPlan, ApiError> {
        let collector = GarbageCollector::new(&self.inner.data_root, self.inner.db.clone())?;
        Ok(collector.plan(retention).await?)
    }

    /// Apply a generated plan.
    ///
    /// Equivalent to [`Launcher::gc_apply_cancellable`] with no token.
    pub async fn gc_apply(&self, plan: &GcPlan) -> Result<GcReport, ApiError> {
        self.gc_apply_cancellable(plan, None).await
    }

    /// Apply a generated plan, optionally stopping after the current candidate.
    ///
    /// Cancellation is cooperative at candidate boundaries: files already removed stay
    /// removed (each deletion is re-checked and journaled), and the return value is a
    /// typed [`ApiErrorCode::Cancelled`] instead of a half-finished success.
    pub async fn gc_apply_cancellable(
        &self,
        plan: &GcPlan,
        cancel: Option<CancelToken>,
    ) -> Result<GcReport, ApiError> {
        let operation = OperationId::new();
        self.emit(LauncherEvent::Maintenance {
            operation,
            phase: MaintenancePhase::Started,
            done: 0,
            total: plan.candidates.len() as u64,
            detail: Some("garbage_collection".to_owned()),
        });
        let collector = GarbageCollector::new(&self.inner.data_root, self.inner.db.clone())?;
        let control = GcControl::new();
        let mut apply = Box::pin(collector.apply(plan, &control));
        let result = match cancel {
            Some(token) => {
                if token.is_cancelled() {
                    control.cancel();
                }
                tokio::select! {
                    result = &mut apply => result,
                    _ = token.cancelled() => {
                        control.cancel();
                        apply.await
                    }
                }
            }
            None => apply.await,
        };
        match result {
            Ok(report) if report.cancelled => {
                let api = ApiError::new(
                    ApiErrorCode::Cancelled,
                    format!(
                        "garbage collection stopped after {} of {} candidate(s)",
                        report.deleted.len(),
                        report.planned_candidates
                    ),
                );
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Failed,
                    done: report.deleted.len() as u64,
                    total: report.planned_candidates as u64,
                    detail: Some("garbage_collection cancelled".to_owned()),
                });
                Err(api)
            }
            Ok(report) => {
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Finished,
                    done: report.deleted.len() as u64,
                    total: report.planned_candidates as u64,
                    detail: Some(format!("{} bytes reclaimed", report.reclaimed_bytes)),
                });
                Ok(report)
            }
            Err(error) => {
                let api = ApiError::from(error);
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Failed,
                    done: 0,
                    total: 0,
                    detail: Some(api.message.clone()),
                });
                Err(api)
            }
        }
    }

    /// Read-only integrity scan.
    pub async fn integrity_scan(&self, id: &InstanceId) -> Result<IntegrityReport, ApiError> {
        let request = RepairRequest::new(id.clone());
        Ok(self.inner.integrity.scan(&request.integrity).await?)
    }

    /// Plan a relocation without moving anything.
    pub async fn relocate_plan(
        &self,
        request: RelocateRequest,
    ) -> Result<RelocationPlan, ApiError> {
        let relocator =
            launcher_storage::Relocator::new(&self.inner.data_root, self.inner.db.clone())?;
        Ok(relocator.plan(&request.into()).await?)
    }

    /// Apply a ready relocation and reload the storage manager.
    ///
    /// Equivalent to [`Launcher::relocate_apply_cancellable`] with no token.
    pub async fn relocate_apply(
        &self,
        plan: &RelocationPlan,
    ) -> Result<RelocationOutcome, ApiError> {
        self.relocate_apply_cancellable(plan, None).await
    }

    /// Apply a ready relocation, unless cancellation was already requested.
    ///
    /// A relocation keeps its old root live until the atomic `storage.json` switch, so
    /// the only safe cancellation point is before the copy starts. A token cancelled
    /// while the copy is running is ignored on purpose: aborting mid-copy would leave
    /// a staging directory and a pending migration row behind. The operation then
    /// either finishes the switch or fails through its own rollback path.
    pub async fn relocate_apply_cancellable(
        &self,
        plan: &RelocationPlan,
        cancel: Option<CancelToken>,
    ) -> Result<RelocationOutcome, ApiError> {
        let operation = OperationId::new();
        if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            let api = ApiError::new(ApiErrorCode::Cancelled, "relocation cancelled before copy");
            self.emit(LauncherEvent::Maintenance {
                operation,
                phase: MaintenancePhase::Failed,
                done: 0,
                total: plan.files,
                detail: Some("relocation cancelled".to_owned()),
            });
            return Err(api);
        }
        let observer = RelocationEventObserver::new(self.inner.events.clone(), operation);
        let relocator =
            launcher_storage::Relocator::new(&self.inner.data_root, self.inner.db.clone())?;
        self.emit(LauncherEvent::Maintenance {
            operation,
            phase: MaintenancePhase::Started,
            done: 0,
            total: plan.files,
            detail: Some("relocation".to_owned()),
        });
        let result = relocator.relocate(plan, &observer).await;
        match result {
            Ok(report) => {
                self.inner.storage.reload().await?;
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Finished,
                    done: report.files,
                    total: plan.files,
                    detail: Some("relocation".to_owned()),
                });
                Ok(RelocationOutcome {
                    migration_id: report.migration_id,
                    source_root_id: report.source_root_id,
                    target_root_id: report.target_root_id,
                    target_path: report.target_path,
                    files: report.files,
                    bytes: report.bytes,
                    source_cleanup_error: report.source_cleanup_error,
                })
            }
            Err(error) => {
                let api = ApiError::from(error);
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Failed,
                    done: 0,
                    total: plan.files,
                    detail: Some(api.message.clone()),
                });
                Err(api)
            }
        }
    }

    /// Create a backup.
    ///
    /// Equivalent to [`Launcher::backup_create_cancellable`] with no token.
    pub async fn backup_create(
        &self,
        request: CreateBackupRequest,
    ) -> Result<BackupInfo, ApiError> {
        self.backup_create_cancellable(request, None).await
    }

    /// Create a backup, aborting at the next safe checkpoint when cancelled.
    ///
    /// The archive is written into a temporary file, so a cancelled run leaves no
    /// partial archive and the database row ends in `cancelled`.
    pub async fn backup_create_cancellable(
        &self,
        request: CreateBackupRequest,
        cancel: Option<CancelToken>,
    ) -> Result<BackupInfo, ApiError> {
        let id = InstanceId::parse(&request.instance_id)?;
        let manifest = self.inner.instances.get(&id).await?;
        let paths = self.inner.instances.paths(&id)?;
        let operation = OperationId::new();
        self.emit(LauncherEvent::Maintenance {
            operation,
            phase: MaintenancePhase::Started,
            done: 0,
            total: 0,
            detail: Some("backup".to_owned()),
        });
        let observer: Arc<dyn BackupObserver> = Arc::new(BackupEventObserver::new(
            self.inner.events.clone(),
            operation,
            cancel,
        ));
        let summary = match self
            .inner
            .backups
            .create(
                paths.root(),
                &manifest,
                BackupRequest {
                    scope: request.scope,
                    overwrite: request.overwrite,
                },
                observer,
            )
            .await
        {
            Ok(summary) => summary,
            Err(launcher_backup::BackupError::Cancelled) => {
                let api = ApiError::new(ApiErrorCode::Cancelled, "backup cancelled");
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Failed,
                    done: 0,
                    total: 0,
                    detail: Some("backup cancelled".to_owned()),
                });
                return Err(api);
            }
            Err(error) => return Err(error.into()),
        };
        self.emit(LauncherEvent::Maintenance {
            operation,
            phase: MaintenancePhase::Finished,
            done: summary.size_bytes.unwrap_or(0),
            total: summary.size_bytes.unwrap_or(0),
            detail: Some("backup".to_owned()),
        });
        Ok(summary.into())
    }

    /// List backups, optionally for one instance.
    pub async fn backups(&self, instance_id: Option<&str>) -> Result<Vec<BackupInfo>, ApiError> {
        Ok(self
            .inner
            .backups
            .list(instance_id)
            .await?
            .into_iter()
            .map(BackupInfo::from)
            .collect())
    }

    /// Verify an archive without restoring it.
    pub async fn backup_verify(
        &self,
        backup_id: &str,
    ) -> Result<launcher_backup::BackupVerification, ApiError> {
        Ok(self.inner.backups.verify(backup_id).await?)
    }

    /// Restore an archive.
    pub async fn restore_backup(
        &self,
        request: RestoreBackupRequest,
    ) -> Result<RestoreOutcome, ApiError> {
        let destination = match request.target {
            RestoreTarget::NewInstance { id, name } => {
                let id = InstanceId::parse(&id)?;
                let instances_root = self
                    .inner
                    .storage
                    .category_root(StorageCategory::Instances)
                    .await?;
                RestoreDestination::NewInstance {
                    instances_root,
                    id,
                    name,
                }
            }
            RestoreTarget::ReplaceInstance { instance_id } => {
                let id = InstanceId::parse(&instance_id)?;
                let paths = self.inner.instances.paths(&id)?;
                RestoreDestination::ReplaceInstance {
                    instance_root: paths.root().to_path_buf(),
                }
            }
        };
        let report = self
            .inner
            .backups
            .restore(&request.backup_id, destination)
            .await?;
        // The backup crate writes the directory and manifest; the index row is the
        // facade's job because only it owns the database lifecycle.
        self.reindex_restored(&report.manifest).await?;
        Ok(RestoreOutcome {
            destination: report.destination,
            manifest: report.manifest,
            files: report.files,
            bytes: report.bytes,
            rollback: report.rollback,
        })
    }

    /// Delete one backup.
    pub async fn delete_backup(&self, backup_id: &str) -> Result<(), ApiError> {
        Ok(self.inner.backups.delete(backup_id).await?)
    }

    /// Apply a retention policy.
    pub async fn backup_retention(
        &self,
        request: BackupRetentionRequest,
    ) -> Result<launcher_backup::RetentionReport, ApiError> {
        let policy = RetentionPolicy {
            keep_latest: request.keep_latest,
            max_age_seconds: request.max_age_seconds,
        };
        Ok(self
            .inner
            .backups
            .apply_retention(request.instance_id.as_deref(), &policy, &request.protected)
            .await?)
    }

    /// Export an instance to a portable or self-contained archive.
    pub async fn export_instance(
        &self,
        request: ExportInstanceRequest,
    ) -> Result<ExportOutcome, ApiError> {
        let id = InstanceId::parse(&request.instance_id)?;
        let manifest = self.inner.instances.get(&id).await?;
        let paths = self.inner.instances.paths(&id)?;
        let operation = OperationId::new();
        let observer: Arc<dyn BackupObserver> = Arc::new(BackupEventObserver::new(
            self.inner.events.clone(),
            operation,
            None,
        ));
        let destination = request.destination.clone();
        let instance_root = paths.root().to_path_buf();
        let created_at =
            format_timestamp(now_unix()).map_err(|error| ApiError::internal(error.to_string()))?;
        let mode = request.mode;
        let overwrite = request.overwrite;
        let observer_for_task = Arc::clone(&observer);
        let report = tokio::task::spawn_blocking(move || {
            launcher_backup::export_instance(
                ExportRequest {
                    destination: &destination,
                    instance_root: &instance_root,
                    instance: &manifest,
                    mode,
                    created_at,
                    launcher_version: env!("CARGO_PKG_VERSION").to_owned(),
                    overwrite,
                },
                observer_for_task.as_ref(),
            )
        })
        .await??;
        let loss = report
            .manifest
            .loss
            .iter()
            .map(|entry| ExportLossInfo {
                path: entry.path.clone(),
                reason: loss_reason_label(entry.reason).to_owned(),
            })
            .collect();
        Ok(ExportOutcome {
            path: report.path,
            loss,
            artifacts: report.manifest.artifacts.len(),
            files: report.manifest.files.len(),
        })
    }

    /// Import an archive, instance directory or plain game directory.
    pub async fn import_instance(
        &self,
        request: ImportInstanceRequest,
    ) -> Result<ImportOutcome, ApiError> {
        let instances_root = self
            .inner
            .storage
            .category_root(StorageCategory::Instances)
            .await?;
        let mut source = ImportRequest::new(request.source, instances_root);
        source.name = request.name;
        source.instance_id = request.id;
        source.game_version = request.game_version;
        source.loader = request.loader;
        source.java_major = request.java_major;
        let operation = OperationId::new();
        let observer: Arc<dyn BackupObserver> = Arc::new(BackupEventObserver::new(
            self.inner.events.clone(),
            operation,
            None,
        ));
        let observer_for_task = Arc::clone(&observer);
        let report = tokio::task::spawn_blocking(move || {
            launcher_backup::import_instance(source, observer_for_task.as_ref())
        })
        .await??;
        self.reindex_restored(&report.instance).await?;
        Ok(ImportOutcome {
            source_kind: import_kind_label(report.source_kind),
            instance: report.instance,
            root: report.root,
            files_imported: report.files_imported,
            bytes_imported: report.bytes_imported,
            unknown_files: report.unknown_files,
            excluded: report
                .excluded
                .into_iter()
                .map(|entry| ImportExclusionInfo {
                    path: entry.path,
                    reason: import_exclusion_label(entry.reason).to_owned(),
                })
                .collect(),
            omitted_artifacts: report.omitted_artifacts.len(),
        })
    }
}

impl Launcher {
    /// Rebuild the derived `instances` row after a restore/import wrote a directory.
    async fn reindex_restored(&self, manifest: &InstanceManifest) -> Result<(), ApiError> {
        let (loader_id, loader_version) = match &manifest.loader.id {
            LoaderId::Vanilla => (None, None),
            other => (
                Some(other.as_str().to_owned()),
                manifest.loader.version.clone(),
            ),
        };
        let record = InstanceRecord {
            id: manifest.id.to_string(),
            name: manifest.name.clone(),
            game_version: manifest.game.version.clone(),
            game_channel: manifest.game.channel.as_str().to_owned(),
            loader_id,
            loader_version,
            state: manifest.installation.status.into(),
            generation: i64::try_from(manifest.installation.generation).unwrap_or(0),
            created_at: manifest.created_at.as_unix(),
            updated_at: manifest.updated_at.unwrap_or(manifest.created_at).as_unix(),
            last_played_at: None,
        };
        self.inner.db.instances().upsert(&record).await?;
        Ok(())
    }
}

struct RelocationEventObserver {
    events: tokio::sync::broadcast::Sender<LauncherEvent>,
    operation: OperationId,
    throttle: Mutex<ProgressThrottle>,
}

impl RelocationEventObserver {
    fn new(events: tokio::sync::broadcast::Sender<LauncherEvent>, operation: OperationId) -> Self {
        Self {
            events,
            operation,
            throttle: Mutex::new(ProgressThrottle::new()),
        }
    }
}

impl RelocationObserver for RelocationEventObserver {
    fn on_event(&self, event: &RelocationEvent) {
        let key = format!("relocate:{}", event.source_root_id);
        let fraction = if event.bytes_total > 0 {
            event.bytes_done as f64 / event.bytes_total as f64
        } else {
            0.0
        };
        let mut throttle = self
            .throttle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !throttle.should_emit(&key, fraction)
            && event.phase != launcher_storage::RelocationPhase::Done
        {
            return;
        }
        let _ = self.events.send(LauncherEvent::Maintenance {
            operation: self.operation,
            phase: MaintenancePhase::Progress,
            done: event.bytes_done,
            total: event.bytes_total,
            detail: Some(relocation_phase_label(event.phase).to_owned()),
        });
    }
}

struct BackupEventObserver {
    events: tokio::sync::broadcast::Sender<LauncherEvent>,
    operation: OperationId,
    throttle: Mutex<ProgressThrottle>,
    cancel: Option<CancelToken>,
}

impl BackupEventObserver {
    fn new(
        events: tokio::sync::broadcast::Sender<LauncherEvent>,
        operation: OperationId,
        cancel: Option<CancelToken>,
    ) -> Self {
        Self {
            events,
            operation,
            throttle: Mutex::new(ProgressThrottle::new()),
            cancel,
        }
    }
}

impl BackupObserver for BackupEventObserver {
    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancelToken::is_cancelled)
    }

    fn on_progress(&self, progress: &BackupProgress) {
        let key = format!("backup:{}", backup_phase_label(progress.phase));
        let fraction = if progress.total > 0 {
            progress.done as f64 / progress.total as f64
        } else {
            0.0
        };
        let mut throttle = self
            .throttle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !throttle.should_emit(&key, fraction) {
            return;
        }
        let _ = self.events.send(LauncherEvent::Maintenance {
            operation: self.operation,
            phase: MaintenancePhase::Progress,
            done: progress.done,
            total: progress.total,
            detail: Some(backup_phase_label(progress.phase).to_owned()),
        });
    }
}

fn relocation_phase_label(phase: launcher_storage::RelocationPhase) -> &'static str {
    match phase {
        launcher_storage::RelocationPhase::Preflight => "preflight",
        launcher_storage::RelocationPhase::Copy => "copy",
        launcher_storage::RelocationPhase::Verify => "verify",
        launcher_storage::RelocationPhase::Switch => "switch",
        launcher_storage::RelocationPhase::Cleanup => "cleanup",
        launcher_storage::RelocationPhase::Done => "done",
    }
}

fn backup_phase_label(phase: BackupPhase) -> &'static str {
    match phase {
        BackupPhase::Collecting => "collecting",
        BackupPhase::Writing => "writing",
        BackupPhase::Verifying => "verifying",
        BackupPhase::Extracting => "extracting",
        BackupPhase::Importing => "importing",
    }
}

fn import_kind_label(kind: launcher_backup::ImportKind) -> String {
    match kind {
        launcher_backup::ImportKind::BackupArchive => "backup_archive",
        launcher_backup::ImportKind::ExportArchive => "export_archive",
        launcher_backup::ImportKind::InstanceArchive => "instance_archive",
        launcher_backup::ImportKind::InstanceDirectory => "instance_directory",
        launcher_backup::ImportKind::GameDirectory => "game_directory",
    }
    .to_owned()
}

fn loss_reason_label(reason: launcher_backup::LossReason) -> &'static str {
    match reason {
        launcher_backup::LossReason::NotIncludedInPortable => "not_included_in_portable",
        launcher_backup::LossReason::ExcludedByPolicy => "excluded_by_policy",
        launcher_backup::LossReason::NotInScope => "not_in_scope",
        launcher_backup::LossReason::Symlink => "symlink",
        launcher_backup::LossReason::LocalPathReplaced => "local_path_replaced",
    }
}

fn import_exclusion_label(reason: launcher_backup::ImportExclusionReason) -> &'static str {
    match reason {
        launcher_backup::ImportExclusionReason::LocalUserData => "local_user_data",
        launcher_backup::ImportExclusionReason::Symlink => "symlink",
        launcher_backup::ImportExclusionReason::Unreadable => "unreadable",
    }
}
