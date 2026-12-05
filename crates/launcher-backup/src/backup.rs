//! Backup manager: archive lifecycle, database mirror and verified restore.
//!
//! The manager owns the `Backups` directory. Every archive is written under
//! `<backups>/<instance>/<backup-id>.zip` and mirrored into `backup_jobs`; the
//! archive itself is the durable record, the job row is the index.
//!
//! Restore is deliberately two-step: verify the archive, extract into a sibling
//! staging directory, then swap it in. Replacing a live instance keeps the old
//! directory as a rollback snapshot instead of deleting it.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use launcher_core::{
    GameSpec, InstanceId, InstanceManifest, LoaderId, LoaderSpec, MANIFEST_SCHEMA_VERSION,
    MemorySpec, RuntimeSpec, RuntimeStrategy,
};
use launcher_db::{BackupJobRecord, BackupKind, Database, JobState};
use launcher_storage::{StorageCategory, StorageManager};
use launcher_utils::{
    Timestamp, atomic_write, now_unix, remove_dir_all_retry, safe_join, unique_temp_name,
};
use tokio::task::spawn_blocking;
use tracing::debug;
use uuid::Uuid;

use crate::archive::{
    ArchiveCreateRequest, BackupManifest, BackupObserver, BackupVerification, NoopObserver,
    create_archive, verify_backup,
};
use crate::error::{BackupError, Result};
use crate::scope::{BackupScope, ScopeRules, select_files};

/// How many newest backups a retention pass keeps by default.
pub const DEFAULT_KEEP_LATEST: usize = 5;

/// One archive in the `backup_jobs` index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupSummary {
    /// Backup id (also the archive file stem).
    pub id: String,
    /// Source instance id, when the instance row still exists.
    pub instance_id: Option<String>,
    /// What the backup captured.
    pub kind: BackupKind,
    /// Current job state.
    pub state: JobState,
    /// Unix seconds when the job was queued.
    pub created_at: i64,
    /// Absolute archive path.
    pub path: PathBuf,
    /// Compressed archive size, when completed.
    pub size_bytes: Option<u64>,
    /// Payload file count, when the manifest could be read.
    pub file_count: Option<u64>,
}

impl BackupSummary {
    fn from_record(record: BackupJobRecord) -> Self {
        Self {
            id: record.id,
            instance_id: record.instance_id,
            kind: record.kind,
            state: record.state,
            created_at: record.created_at,
            path: PathBuf::from(record.destination),
            size_bytes: record
                .size_bytes
                .and_then(|value| u64::try_from(value).ok()),
            file_count: None,
        }
    }
}

/// What to back up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRequest {
    /// Capture scope.
    pub scope: BackupScope,
    /// Replace an existing archive path instead of refusing.
    pub overwrite: bool,
}

impl Default for BackupRequest {
    fn default() -> Self {
        Self {
            scope: BackupScope::Full,
            overwrite: false,
        }
    }
}

/// Keep the newest N backups and optionally drop anything older than an age.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Newest backups kept per instance.
    pub keep_latest: usize,
    /// Maximum age in seconds; `None` disables the age rule.
    pub max_age_seconds: Option<i64>,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            keep_latest: DEFAULT_KEEP_LATEST,
            max_age_seconds: None,
        }
    }
}

/// Pure retention decision.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RetentionPlan {
    /// Backups to keep.
    pub keep: Vec<String>,
    /// Backups to remove.
    pub remove: Vec<String>,
}

/// What a retention pass actually did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RetentionReport {
    /// Backups kept.
    pub kept: Vec<String>,
    /// Backups removed.
    pub removed: Vec<String>,
    /// Deletion failures, id and message.
    pub failures: Vec<(String, String)>,
}

/// Where a restore should land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreDestination {
    /// Create a new instance under `instances_root`.
    NewInstance {
        /// Instances root.
        instances_root: PathBuf,
        /// New instance id.
        id: InstanceId,
        /// Optional display name; the archive name is used otherwise.
        name: Option<String>,
    },
    /// Replace an existing instance directory, keeping a rollback snapshot.
    ReplaceInstance {
        /// Existing instance root.
        instance_root: PathBuf,
    },
}

/// Result of a restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    /// Final instance directory.
    pub destination: PathBuf,
    /// Manifest written for the restored instance.
    pub manifest: InstanceManifest,
    /// Files written.
    pub files: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Where the previous instance directory was moved, for a replace.
    pub rollback: Option<PathBuf>,
}

/// Backup, restore and retention service.
#[derive(Clone)]
pub struct BackupManager {
    database: Database,
    backups_root: PathBuf,
    launcher_version: String,
    restoring: Arc<Mutex<HashSet<String>>>,
}

impl BackupManager {
    /// Create a manager over an explicit `Backups` root.
    ///
    /// Relative roots are resolved against the current directory once, so later
    /// calls never depend on a process-wide current directory change.
    pub fn new(
        database: Database,
        backups_root: impl Into<PathBuf>,
        launcher_version: impl Into<String>,
    ) -> Result<Self> {
        let root = backups_root.into();
        if root.as_os_str().is_empty() {
            return Err(BackupError::Io {
                path: root,
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "backups root is empty",
                ),
            });
        }
        let root = if root.is_absolute() {
            root
        } else {
            std::path::absolute(&root).map_err(|error| BackupError::io(&root, error))?
        };
        std::fs::create_dir_all(&root).map_err(|error| BackupError::io(&root, error))?;
        Ok(Self {
            database,
            backups_root: root,
            launcher_version: launcher_version.into(),
            restoring: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Create a manager using the storage manager's `Backups` category root.
    pub async fn for_storage(
        storage: &dyn StorageManager,
        database: Database,
        launcher_version: impl Into<String>,
    ) -> Result<Self> {
        let root = storage.category_root(StorageCategory::Backups).await?;
        Self::new(database, root, launcher_version)
    }

    /// Root every archive is written under.
    pub fn backups_root(&self) -> &Path {
        &self.backups_root
    }

    /// Create a backup for one instance.
    ///
    /// The archive is written on the blocking pool; the database row moves
    /// through queued -> running -> completed/failed/cancelled.
    pub async fn create(
        &self,
        instance_root: &Path,
        instance: &InstanceManifest,
        request: BackupRequest,
        observer: Arc<dyn BackupObserver>,
    ) -> Result<BackupSummary> {
        instance.validate()?;
        let backup_id = Uuid::new_v4().to_string();
        let now = now_unix();
        let created_at = Timestamp::from_unix(now).to_rfc3339()?;
        let destination = safe_join(
            &self.backups_root,
            Path::new(&format!("{}/{}.zip", instance.id, backup_id)),
        )?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| BackupError::io(parent, error))?;
        }

        let record = BackupJobRecord {
            id: backup_id.clone(),
            instance_id: Some(instance.id.as_str().to_owned()),
            kind: request.scope.backup_kind(),
            state: JobState::Queued,
            destination: destination.display().to_string(),
            size_bytes: None,
            created_at: now,
            started_at: None,
            finished_at: None,
            error: None,
        };
        let jobs = self.database.backup_jobs();
        jobs.insert(&record).await?;
        jobs.start(&backup_id, now).await?;

        let root = instance_root.to_path_buf();
        let manifest = instance.clone();
        let scope = request.scope.clone();
        let launcher_version = self.launcher_version.clone();
        let archive_id = backup_id.clone();
        let archive_path = destination.clone();
        let overwrite = request.overwrite;

        let worker = spawn_blocking(move || {
            let rules = ScopeRules::new(&scope, &manifest.paths.game_directory)?;
            let selection = select_files(&root, &rules)?;
            create_archive(
                ArchiveCreateRequest {
                    destination: &archive_path,
                    instance_root: &root,
                    instance: &manifest,
                    archive_id,
                    created_at,
                    launcher_version,
                    scope,
                    selection: &selection,
                    overwrite,
                },
                observer.as_ref(),
            )
        })
        .await
        .map_err(|error| BackupError::Worker(error.to_string()))?;

        let manifest = match worker {
            Ok(manifest) => manifest,
            Err(error) => {
                match &error {
                    BackupError::Cancelled => {
                        let _ = jobs.cancel(&backup_id, now_unix()).await;
                    }
                    _ => {
                        let _ = jobs.fail(&backup_id, now_unix(), &error.to_string()).await;
                    }
                }
                return Err(error);
            }
        };

        let size = std::fs::metadata(&destination)
            .map_err(|error| BackupError::io(&destination, error))?
            .len();
        jobs.complete(
            &backup_id,
            now_unix(),
            i64::try_from(size).unwrap_or(i64::MAX),
        )
        .await?;

        debug!(
            backup = %backup_id,
            instance = %instance.id,
            files = manifest.files.len(),
            "backup completed"
        );
        Ok(BackupSummary {
            id: backup_id,
            instance_id: Some(instance.id.as_str().to_owned()),
            kind: manifest.scope.backup_kind(),
            state: JobState::Completed,
            created_at: now,
            path: destination,
            size_bytes: Some(size),
            file_count: Some(u64::try_from(manifest.files.len()).unwrap_or(u64::MAX)),
        })
    }

    /// List backups for one instance, or every completed backup.
    pub async fn list(&self, instance_id: Option<&str>) -> Result<Vec<BackupSummary>> {
        let records = match instance_id {
            Some(id) => self.database.backup_jobs().list_by_instance(id).await?,
            None => {
                self.database
                    .backup_jobs()
                    .list_by_state(JobState::Completed)
                    .await?
            }
        };
        Ok(records
            .into_iter()
            .map(BackupSummary::from_record)
            .collect())
    }

    /// Verify one archive without touching an instance.
    pub async fn verify(&self, backup_id: &str) -> Result<BackupVerification> {
        let record = self.record(backup_id).await?;
        let path = PathBuf::from(record.destination);
        spawn_blocking(move || verify_backup(&path, &NoopObserver))
            .await
            .map_err(|error| BackupError::Worker(error.to_string()))?
    }

    /// Delete one backup. A restore in progress protects its archive.
    pub async fn delete(&self, backup_id: &str) -> Result<()> {
        if self.is_restoring(backup_id) {
            return Err(BackupError::BackupInUse {
                id: backup_id.to_owned(),
            });
        }
        let record = self.record(backup_id).await?;
        if matches!(record.state, JobState::Running) {
            return Err(BackupError::BackupInUse {
                id: backup_id.to_owned(),
            });
        }
        let path = PathBuf::from(&record.destination);
        let resolved = launcher_utils::paths::canonicalize_within(&self.backups_root, &path)
            .map_err(|error| BackupError::UnsafeEntry {
                entry: path.display().to_string(),
                reason: error.to_string(),
            })?;
        launcher_utils::remove_file_retry(&resolved)?;
        self.database.backup_jobs().delete(backup_id).await?;
        debug!(backup = %backup_id, "deleted backup");
        Ok(())
    }

    /// Restore one archive.
    pub async fn restore(
        &self,
        backup_id: &str,
        destination: RestoreDestination,
    ) -> Result<RestoreReport> {
        let _slot = RestoreSlot::acquire(Arc::clone(&self.restoring), backup_id)?;
        let record = self.record(backup_id).await?;
        let archive_path = PathBuf::from(record.destination);

        let verification = {
            let path = archive_path.clone();
            spawn_blocking(move || verify_backup(&path, &NoopObserver))
                .await
                .map_err(|error| BackupError::Worker(error.to_string()))??
        };
        if !verification.is_valid() {
            return Err(BackupError::invalid_archive(format!(
                "backup `{backup_id}` failed verification with {} problem(s)",
                verification.problems.len()
            )));
        }
        let backup_manifest = verification.manifest;

        let (target, new_id, new_name, replace, existing) = match destination {
            RestoreDestination::NewInstance {
                instances_root,
                id,
                name,
            } => {
                let target = safe_join(&instances_root, Path::new(id.as_str()))?;
                if target.exists() {
                    return Err(BackupError::TargetExists { path: target });
                }
                (target, id, name, false, None)
            }
            RestoreDestination::ReplaceInstance { instance_root } => {
                if !instance_root.is_dir() {
                    return Err(BackupError::MissingInstanceManifest {
                        path: instance_root.join("instance.json"),
                    });
                }
                let existing = read_manifest(&instance_root.join("instance.json"))?;
                (
                    instance_root,
                    existing.id.clone(),
                    None,
                    true,
                    Some(existing),
                )
            }
        };

        let parent = target
            .parent()
            .ok_or_else(|| BackupError::invalid_archive("restore target has no parent"))?
            .to_path_buf();
        std::fs::create_dir_all(&parent).map_err(|error| BackupError::io(&parent, error))?;
        let stage = parent.join(unique_temp_name("restore"));

        let plan = RestorePlan {
            archive_path,
            stage: stage.clone(),
            target,
            new_id,
            new_name,
            replace,
            existing,
            backup: backup_manifest,
        };
        let report = spawn_blocking(move || restore_plan(plan))
            .await
            .map_err(|error| BackupError::Worker(error.to_string()))?;
        if report.is_err() {
            let _ = remove_dir_all_retry(&stage);
        }
        report
    }

    /// Apply a retention policy to one instance, or to every completed backup.
    ///
    /// `protected` ids are never deleted (for example the archive the user is
    /// looking at in the UI). The pass never deletes an archive being restored.
    pub async fn apply_retention(
        &self,
        instance_id: Option<&str>,
        policy: &RetentionPolicy,
        protected: &[String],
    ) -> Result<RetentionReport> {
        let mut summaries = self.list(instance_id).await?;
        summaries.retain(|summary| summary.state == JobState::Completed);
        let plan = plan_retention(&summaries, policy, now_unix(), protected);
        let mut report = RetentionReport {
            kept: plan.keep,
            removed: Vec::new(),
            failures: Vec::new(),
        };
        for id in plan.remove {
            match self.delete(&id).await {
                Ok(()) => report.removed.push(id),
                Err(error) => report.failures.push((id, error.to_string())),
            }
        }
        Ok(report)
    }

    async fn record(&self, backup_id: &str) -> Result<BackupJobRecord> {
        self.database
            .backup_jobs()
            .get(backup_id)
            .await?
            .ok_or_else(|| BackupError::BackupNotFound {
                id: backup_id.to_owned(),
            })
    }

    fn is_restoring(&self, backup_id: &str) -> bool {
        self.restoring
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(backup_id)
    }
}

struct RestoreSlot {
    set: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl RestoreSlot {
    fn acquire(set: Arc<Mutex<HashSet<String>>>, id: &str) -> Result<Self> {
        let mut guard = set.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.insert(id.to_owned()) {
            return Err(BackupError::BackupInUse { id: id.to_owned() });
        }
        drop(guard);
        Ok(Self {
            set,
            id: id.to_owned(),
        })
    }
}

impl Drop for RestoreSlot {
    fn drop(&mut self) {
        let mut guard = self
            .set
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&self.id);
    }
}

struct RestorePlan {
    archive_path: PathBuf,
    stage: PathBuf,
    target: PathBuf,
    new_id: InstanceId,
    new_name: Option<String>,
    replace: bool,
    existing: Option<InstanceManifest>,
    backup: BackupManifest,
}

fn restore_plan(plan: RestorePlan) -> Result<RestoreReport> {
    let extract = crate::archive::extract_backup(&plan.archive_path, &plan.stage, &NoopObserver)?;
    let embedded = read_optional_manifest(&plan.stage.join("instance.json"))?;

    let mut manifest = match (&embedded, &plan.existing) {
        (Some(manifest), _) => manifest.clone(),
        (None, Some(existing)) => existing.clone(),
        (None, None) => manifest_from_backup(&plan.backup)?,
    };

    let now = Timestamp::now();
    if let Some(existing) = &plan.existing {
        manifest.id = existing.id.clone();
        manifest.name = existing.name.clone();
        manifest.created_at = existing.created_at;
    } else {
        manifest.id = plan.new_id.clone();
        if let Some(name) = &plan.new_name {
            manifest.name = name.clone();
        }
        manifest.created_at = now;
    }
    manifest.schema_version = MANIFEST_SCHEMA_VERSION;
    manifest.updated_at = Some(now);
    manifest.validate()?;

    let manifest_path = plan.stage.join("instance.json");
    atomic_write(&manifest_path, &manifest.to_json_vec()?)?;

    let rollback = if plan.replace {
        if !plan.target.is_dir() {
            return Err(BackupError::MissingInstanceManifest {
                path: plan.target.join("instance.json"),
            });
        }
        let parent = plan
            .target
            .parent()
            .ok_or_else(|| BackupError::invalid_archive("instance root has no parent"))?;
        let rollback = parent.join(unique_temp_name("rollback"));
        std::fs::rename(&plan.target, &rollback)
            .map_err(|error| BackupError::io(&plan.target, error))?;
        if let Err(error) = std::fs::rename(&plan.stage, &plan.target) {
            let _ = std::fs::rename(&rollback, &plan.target);
            return Err(BackupError::io(&plan.target, error));
        }
        Some(rollback)
    } else {
        std::fs::rename(&plan.stage, &plan.target)
            .map_err(|error| BackupError::io(&plan.target, error))?;
        None
    };

    debug!(
        backup = %plan.backup.archive_id,
        target = %plan.target.display(),
        files = extract.files,
        "restored backup"
    );
    Ok(RestoreReport {
        destination: plan.target,
        manifest,
        files: extract.files,
        bytes: extract.bytes,
        rollback,
    })
}

fn read_optional_manifest(path: &Path) -> Result<Option<InstanceManifest>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(InstanceManifest::from_json_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(BackupError::io(path, error)),
    }
}

fn read_manifest(path: &Path) -> Result<InstanceManifest> {
    let bytes = std::fs::read(path).map_err(|error| BackupError::io(path, error))?;
    Ok(InstanceManifest::from_json_slice(&bytes)?)
}

pub(crate) fn manifest_from_backup(backup: &BackupManifest) -> Result<InstanceManifest> {
    let id = InstanceId::parse(&backup.instance_id)?;
    let loader = LoaderId::parse(&backup.loader_id)?;
    let mut manifest = InstanceManifest::new(
        id,
        backup.instance_name.clone(),
        GameSpec {
            version: backup.game_version.clone(),
            channel: backup.game_channel,
        },
        LoaderSpec {
            id: loader,
            version: backup.loader_version.clone(),
        },
        RuntimeSpec {
            strategy: RuntimeStrategy::Managed,
            java_major: backup.runtime.java_major,
            custom_path: None,
        },
        MemorySpec::default(),
    );
    manifest.created_at = Timestamp::now();
    Ok(manifest)
}

/// Decide which backups a retention pass keeps.
///
/// Newest first, ties broken by id. A protected id is always kept. A backup is
/// removed when it is beyond `keep_latest` or older than `max_age_seconds`.
pub fn plan_retention(
    backups: &[BackupSummary],
    policy: &RetentionPolicy,
    now: i64,
    protected: &[String],
) -> RetentionPlan {
    let protected: BTreeSet<&str> = protected.iter().map(String::as_str).collect();
    let mut ordered: Vec<&BackupSummary> = backups.iter().collect();
    ordered.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });

    let mut plan = RetentionPlan::default();
    for (index, backup) in ordered.iter().enumerate() {
        let too_old = policy
            .max_age_seconds
            .is_some_and(|age| now.saturating_sub(backup.created_at) > age);
        let beyond_count = index >= policy.keep_latest;
        if protected.contains(backup.id.as_str()) || (!too_old && !beyond_count) {
            plan.keep.push(backup.id.clone());
        } else {
            plan.remove.push(backup.id.clone());
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str, created_at: i64) -> BackupSummary {
        BackupSummary {
            id: id.to_owned(),
            instance_id: Some("survival".to_owned()),
            kind: BackupKind::Full,
            state: JobState::Completed,
            created_at,
            path: PathBuf::from(format!("{id}.zip")),
            size_bytes: Some(1),
            file_count: Some(1),
        }
    }

    #[test]
    fn retention_keeps_the_newest_n_and_protected_ids() {
        let backups = vec![
            summary("old", 10),
            summary("new", 30),
            summary("middle", 20),
            summary("keep-me", 5),
        ];
        let plan = plan_retention(
            &backups,
            &RetentionPolicy {
                keep_latest: 2,
                max_age_seconds: None,
            },
            100,
            &["keep-me".to_owned()],
        );
        assert_eq!(plan.keep, vec!["new", "middle", "keep-me"]);
        assert_eq!(plan.remove, vec!["old"]);
    }

    #[test]
    fn retention_age_rule_removes_old_backups() {
        let backups = vec![summary("new", 90), summary("old", 10)];
        let plan = plan_retention(
            &backups,
            &RetentionPolicy {
                keep_latest: 5,
                max_age_seconds: Some(50),
            },
            100,
            &[],
        );
        assert_eq!(plan.keep, vec!["new"]);
        assert_eq!(plan.remove, vec!["old"]);
    }

    #[test]
    fn retention_zero_keeps_nothing_unprotected() {
        let backups = vec![summary("a", 1), summary("b", 2)];
        let plan = plan_retention(
            &backups,
            &RetentionPolicy {
                keep_latest: 0,
                max_age_seconds: None,
            },
            10,
            &[],
        );
        assert!(plan.keep.is_empty());
        assert_eq!(plan.remove.len(), 2);
    }

    #[test]
    fn restore_slot_is_exclusive_and_released_on_drop() {
        let set = Arc::new(Mutex::new(HashSet::new()));
        let slot = RestoreSlot::acquire(Arc::clone(&set), "one").expect("first");
        assert!(RestoreSlot::acquire(Arc::clone(&set), "one").is_err());
        drop(slot);
        assert!(RestoreSlot::acquire(Arc::clone(&set), "one").is_ok());
    }
}
