//! Transactional storage-root relocation.
//!
//! Relocation keeps the old root authoritative until the new copy is complete
//! and every object hash matches. The switch is the atomic `storage.json` write;
//! only after that do we update the database mirror and delete the old tree.
//!
//! ```text
//! preflight -> copy -> verify -> rename staging -> save config -> DB switch -> delete source
//! ```
//!
//! Any failure before the config save removes the new copy and leaves the old
//! root untouched. A crash after the config save leaves the source as a harmless
//! duplicate; the `storage_migrations` row records what happened and
//! [`crate::migrations::MigrationAudit::recover_interrupted`] can close it out.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use launcher_db::{Database, StorageCategory, StorageMigrationRecord, StorageMigrationState};
use launcher_utils::{
    ContentHash, HashAlgorithm, copy_atomic, create_dir_all, hash_file, now_unix,
    remove_dir_all_retry, verify_file,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::StorageError;
use crate::maintenance::{absolute_root, lock_is_held, short_suffix, try_maintenance_lock};
use crate::roots::{StorageConfig, StorageRoot};
use crate::transactions::TransactionManager;

/// Request to move one configured root to a new path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelocationRequest {
    /// Root being moved.
    pub source_root_id: String,
    /// Root id that will serve the target path.
    pub target_root_id: String,
    /// New absolute path.
    pub target_path: PathBuf,
}

/// What relocation will do, plus any reason it must not start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelocationPlan {
    /// Root being moved.
    pub source_root_id: String,
    /// Root id that will serve the target.
    pub target_root_id: String,
    /// Current path.
    pub source_path: PathBuf,
    /// New path.
    pub target_path: PathBuf,
    /// Category both roots serve.
    pub category: StorageCategory,
    /// Regular files found.
    pub files: u64,
    /// Bytes found.
    pub bytes: u64,
    /// Free bytes on the target volume, when known.
    pub available_bytes: Option<u64>,
    /// Whether the target volume can take the copy.
    pub sufficient_space: bool,
    /// Reasons the relocation must not start.
    pub blockers: Vec<String>,
}

impl RelocationPlan {
    /// True when the plan can be applied.
    pub fn is_ready(&self) -> bool {
        self.blockers.is_empty() && self.sufficient_space
    }
}

/// Relocation stage reported to observers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelocationPhase {
    /// Directories and space were checked.
    Preflight,
    /// One file was copied.
    Copy,
    /// One object hash was checked.
    Verify,
    /// The new path became live.
    Switch,
    /// The old tree is being removed.
    Cleanup,
    /// The relocation finished.
    Done,
}

/// Progress event for UI/log consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelocationEvent {
    /// Stage.
    pub phase: RelocationPhase,
    /// Root being moved.
    pub source_root_id: String,
    /// Files completed.
    pub files_done: u64,
    /// Files expected.
    pub files_total: u64,
    /// Bytes completed.
    pub bytes_done: u64,
    /// Bytes expected.
    pub bytes_total: u64,
    /// File currently being handled, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

/// Receives relocation progress. Implementations must not block.
pub trait RelocationObserver: Send + Sync {
    /// Called once per file and once per phase change.
    fn on_event(&self, event: &RelocationEvent);
}

/// Observer that drops every event.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopObserver;

impl RelocationObserver for NoopObserver {
    fn on_event(&self, _event: &RelocationEvent) {}
}

/// Result of a completed relocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelocationReport {
    /// Audit row id.
    pub migration_id: String,
    /// Root that was moved.
    pub source_root_id: String,
    /// Root that now serves the path.
    pub target_root_id: String,
    /// New path.
    pub target_path: PathBuf,
    /// Files copied.
    pub files: u64,
    /// Bytes copied.
    pub bytes: u64,
    /// Why the old tree could not be removed, when it was left behind.
    pub source_cleanup_error: Option<String>,
}

/// Moves a storage root to a new path.
#[derive(Debug, Clone)]
pub struct Relocator {
    data_root: PathBuf,
    database: Database,
}

impl Relocator {
    /// Build a relocator for a data root.
    pub fn new(data_root: impl AsRef<Path>, database: Database) -> Result<Self, StorageError> {
        let data_root = absolute_root(data_root.as_ref())?;
        Ok(Self {
            data_root,
            database,
        })
    }

    /// Data root holding `storage.json`.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// Estimate the move and collect every blocker.
    pub async fn plan(&self, request: &RelocationRequest) -> Result<RelocationPlan, StorageError> {
        let _guard = try_maintenance_lock(&self.data_root, false).await?;
        let config = StorageConfig::load_or_default(&self.data_root)?;
        let source = config
            .root_by_id(&request.source_root_id)
            .ok_or_else(|| StorageError::RootNotFound {
                root: request.source_root_id.clone(),
            })?
            .clone();
        let target_path = absolute_root(&request.target_path)?;
        let mut blockers = Vec::new();

        if request.source_root_id == request.target_root_id {
            return Err(StorageError::InvalidRoot {
                root: request.target_root_id.clone(),
                reason: "source and target root ids must differ".to_owned(),
            });
        }
        if source.path == target_path {
            return Err(StorageError::InvalidRoot {
                root: request.target_root_id.clone(),
                reason: "source and target paths are the same".to_owned(),
            });
        }
        if target_path.starts_with(&source.path) || source.path.starts_with(&target_path) {
            return Err(StorageError::InvalidPath {
                path: target_path.display().to_string(),
                reason: "source and target must not contain each other".to_owned(),
            });
        }
        if let Some(existing) = config.root_by_id(&request.target_root_id) {
            if existing.category != source.category {
                return Err(StorageError::InvalidRoot {
                    root: request.target_root_id.clone(),
                    reason: "target root serves a different category".to_owned(),
                });
            }
            if existing.path != target_path {
                blockers.push(format!(
                    "target root `{}` already points at `{}`",
                    existing.id,
                    existing.path.display()
                ));
            }
        }
        if target_path.exists() && !directory_is_empty(&target_path)? {
            blockers.push(format!(
                "target path `{}` is not empty",
                target_path.display()
            ));
        }

        let (files, bytes) = count_tree(&source.path)?;
        let available = available_space_for(&target_path);
        let sufficient_space = available.is_none_or(|free| free >= bytes);
        if !sufficient_space {
            blockers.push(format!(
                "target volume has {} bytes free, need {}",
                available.unwrap_or(0),
                bytes
            ));
        }
        blockers.extend(self.root_blockers(&source).await?);

        Ok(RelocationPlan {
            source_root_id: source.id,
            target_root_id: request.target_root_id.clone(),
            source_path: source.path,
            target_path,
            category: source.category,
            files,
            bytes,
            available_bytes: available,
            sufficient_space,
            blockers,
        })
    }

    /// Execute a ready plan.
    ///
    /// This rewrites `storage.json`, so a long-lived [`crate::LocalStorage`] must
    /// call [`crate::LocalStorage::reload`] afterwards. Instance directories are
    /// moved as part of their `Instances` root; there is no per-instance path
    /// override in the schema.
    pub async fn relocate(
        &self,
        plan: &RelocationPlan,
        observer: &dyn RelocationObserver,
    ) -> Result<RelocationReport, StorageError> {
        if !plan.is_ready() {
            return Err(StorageError::Conflict {
                path: plan.target_path.clone(),
                reason: if plan.blockers.is_empty() {
                    "target volume does not have enough free space".to_owned()
                } else {
                    plan.blockers.join("; ")
                },
            });
        }
        let _guard = try_maintenance_lock(&self.data_root, true).await?;
        let config = StorageConfig::load_or_default(&self.data_root)?;
        let source = config
            .root_by_id(&plan.source_root_id)
            .ok_or_else(|| StorageError::RootNotFound {
                root: plan.source_root_id.clone(),
            })?
            .clone();
        let blockers = self.root_blockers(&source).await?;
        if !blockers.is_empty() {
            return Err(StorageError::Conflict {
                path: source.path.clone(),
                reason: blockers.join("; "),
            });
        }

        let now = now_unix();
        let migration_id = Uuid::new_v4().to_string();
        let target_root = match config.root_by_id(&plan.target_root_id) {
            Some(existing) => {
                let mut root = existing.clone();
                root.path = plan.target_path.clone();
                root.enabled = true;
                root
            }
            None => StorageRoot {
                id: plan.target_root_id.clone(),
                name: format!("Moved {}", source.name),
                path: plan.target_path.clone(),
                category: source.category,
                priority: source.priority,
                enabled: false,
            },
        };
        self.database
            .storage_roots()
            .upsert(&target_root.to_record(now))
            .await?;
        self.database
            .storage_migrations()
            .insert(&StorageMigrationRecord {
                id: migration_id.clone(),
                source_root_id: source.id.clone(),
                target_root_id: target_root.id.clone(),
                status: StorageMigrationState::Pending,
                moved_files: 0,
                moved_bytes: 0,
                created_at: now,
                started_at: None,
                finished_at: None,
                error: None,
            })
            .await?;
        self.database
            .storage_migrations()
            .start(&migration_id, now)
            .await?;

        let result = self
            .copy_and_switch(
                &config,
                &source,
                &target_root,
                plan,
                &migration_id,
                observer,
            )
            .await;
        match result {
            Ok(report) => {
                observer.on_event(&RelocationEvent {
                    phase: RelocationPhase::Done,
                    source_root_id: source.id.clone(),
                    files_done: report.files,
                    files_total: report.files,
                    bytes_done: report.bytes,
                    bytes_total: report.bytes,
                    path: Some(report.target_path.clone()),
                });
                Ok(report)
            }
            Err(error) => {
                let _ = self
                    .database
                    .storage_migrations()
                    .fail(&migration_id, now_unix(), &error.to_string())
                    .await;
                let _ = self
                    .database
                    .storage_roots()
                    .set_enabled(&target_root.id, false)
                    .await;
                Err(error)
            }
        }
    }

    async fn copy_and_switch(
        &self,
        config: &StorageConfig,
        source: &StorageRoot,
        target_root: &StorageRoot,
        plan: &RelocationPlan,
        migration_id: &str,
        observer: &dyn RelocationObserver,
    ) -> Result<RelocationReport, StorageError> {
        let staging = relocation_staging_path(&plan.target_path);
        if staging.exists() {
            return Err(StorageError::Conflict {
                path: staging,
                reason: "a previous relocation left a staging directory; remove it first"
                    .to_owned(),
            });
        }
        let (dirs, files) = walk_tree(&source.path)?;
        let total_files = files.len() as u64;
        let total_bytes = files.iter().map(|file| file.size).sum::<u64>();
        observer.on_event(&RelocationEvent {
            phase: RelocationPhase::Preflight,
            source_root_id: source.id.clone(),
            files_done: 0,
            files_total: total_files,
            bytes_done: 0,
            bytes_total: total_bytes,
            path: Some(staging.clone()),
        });

        let copy_result = (|| -> Result<(u64, u64), StorageError> {
            create_dir_all(&staging)?;
            for dir in &dirs {
                let destination = staging.join(dir);
                create_dir_all(&destination)?;
            }
            let mut done_files = 0u64;
            let mut done_bytes = 0u64;
            for file in &files {
                let destination = staging.join(&file.relative);
                if let Some(parent) = destination.parent() {
                    create_dir_all(parent)?;
                }
                copy_atomic(&file.path, &destination)?;
                observer.on_event(&RelocationEvent {
                    phase: RelocationPhase::Copy,
                    source_root_id: source.id.clone(),
                    files_done: done_files + 1,
                    files_total: total_files,
                    bytes_done: done_bytes + file.size,
                    bytes_total: total_bytes,
                    path: Some(destination.clone()),
                });
                verify_copied(plan.category, &file.relative, &file.path, &destination)?;
                observer.on_event(&RelocationEvent {
                    phase: RelocationPhase::Verify,
                    source_root_id: source.id.clone(),
                    files_done: done_files + 1,
                    files_total: total_files,
                    bytes_done: done_bytes + file.size,
                    bytes_total: total_bytes,
                    path: Some(destination),
                });
                done_files += 1;
                done_bytes += file.size;
            }
            Ok((done_files, done_bytes))
        })();

        let (files_done, bytes_done) = match copy_result {
            Ok(counts) => counts,
            Err(error) => {
                let _ = remove_dir_all_retry(&staging);
                return Err(error);
            }
        };

        if plan.target_path.exists() {
            let _ = remove_dir_all_retry(&staging);
            return Err(StorageError::Conflict {
                path: plan.target_path.clone(),
                reason: "target path appeared while the copy was running".to_owned(),
            });
        }
        std::fs::rename(&staging, &plan.target_path).map_err(|error| {
            let _ = remove_dir_all_retry(&staging);
            StorageError::io(&plan.target_path, error)
        })?;

        // config is the switch: until this write succeeds the old root stays live
        let mut next = config.clone();
        if let Some(root) = next.root_by_id_mut(&target_root.id) {
            root.path = plan.target_path.clone();
            root.enabled = true;
        } else {
            next.roots.push(StorageRoot {
                enabled: true,
                ..target_root.clone()
            });
        }
        if let Some(root) = next.root_by_id_mut(&source.id) {
            root.enabled = false;
        }
        if let Err(error) = next.save(&self.data_root) {
            let _ = remove_dir_all_retry(&plan.target_path);
            return Err(error);
        }

        let target_record = next
            .root_by_id(&target_root.id)
            .map(|root| root.to_record(now_unix()))
            .unwrap_or_else(|| target_root.to_record(now_unix()));
        let source_id = source.id.clone();
        let target_id = target_root.id.clone();
        let migration = migration_id.to_owned();
        let target_record_clone = target_record.clone();
        let source_record = next
            .root_by_id(&source.id)
            .cloned()
            .map(|root| root.to_record(now_unix()))
            .unwrap_or_else(|| {
                let mut disabled = source.to_record(now_unix());
                disabled.enabled = false;
                disabled
            });
        let db_result = self
            .database
            .transaction(move |tx| {
                let now = now_unix();
                tx.execute(
                    "INSERT INTO storage_roots (id, name, path, category, priority, enabled, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (id) DO UPDATE SET
                        name = excluded.name,
                        path = excluded.path,
                        category = excluded.category,
                        priority = excluded.priority,
                        enabled = excluded.enabled",
                    (
                        target_record_clone.id.as_str(),
                        target_record_clone.name.as_str(),
                        target_record_clone.path.as_str(),
                        target_record_clone.category.as_str(),
                        target_record_clone.priority,
                        target_record_clone.enabled as i64,
                        target_record_clone.created_at,
                    ),
                )?;
                tx.execute(
                    "UPDATE storage_roots SET enabled = 0 WHERE id = ?1",
                    (source_record.id.as_str(),),
                )?;
                tx.execute(
                    "UPDATE artifacts SET storage_root_id = ?2 WHERE storage_root_id = ?1",
                    (source_id.as_str(), target_id.as_str()),
                )?;
                tx.execute(
                    "UPDATE runtimes SET storage_root_id = ?2 WHERE storage_root_id = ?1",
                    (source_id.as_str(), target_id.as_str()),
                )?;
                tx.execute(
                    "UPDATE storage_migrations SET status = 'completed', finished_at = ?2, moved_files = ?3, moved_bytes = ?4, error = NULL WHERE id = ?1",
                    (migration.as_str(), now, files_done as i64, bytes_done as i64),
                )?;
                Ok(())
            })
            .await;

        if let Err(error) = db_result {
            // put the old config back and remove the new copy
            let _ = config.save(&self.data_root);
            let _ = remove_dir_all_retry(&plan.target_path);
            return Err(StorageError::Database(error));
        }

        observer.on_event(&RelocationEvent {
            phase: RelocationPhase::Switch,
            source_root_id: source.id.clone(),
            files_done,
            files_total: total_files,
            bytes_done,
            bytes_total: total_bytes,
            path: Some(plan.target_path.clone()),
        });
        observer.on_event(&RelocationEvent {
            phase: RelocationPhase::Cleanup,
            source_root_id: source.id.clone(),
            files_done,
            files_total: total_files,
            bytes_done,
            bytes_total: total_bytes,
            path: Some(source.path.clone()),
        });
        let source_cleanup_error = remove_dir_all_retry(&source.path).err().map(|error| {
            tracing::warn!(
                root = %source.id,
                path = %source.path.display(),
                %error,
                "relocation left the old root behind"
            );
            error.to_string()
        });

        Ok(RelocationReport {
            migration_id: migration_id.to_owned(),
            source_root_id: source.id.clone(),
            target_root_id: target_root.id.clone(),
            target_path: plan.target_path.clone(),
            files: files_done,
            bytes: bytes_done,
            source_cleanup_error,
        })
    }

    async fn root_blockers(&self, root: &StorageRoot) -> Result<Vec<String>, StorageError> {
        let mut blockers = Vec::new();
        let manager = TransactionManager::new(self.database.clone());
        let active = manager.active(&root.path)?;
        if let Some(transaction) = active.first() {
            blockers.push(format!(
                "root `{}` has an open transaction `{}`",
                root.id, transaction.id
            ));
        }
        let locks = root.path.join(crate::maintenance::LOCKS_DIR);
        if let Ok(entries) = std::fs::read_dir(&locks) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && lock_is_held(&path) {
                    blockers.push(format!(
                        "root `{}` has a live lock `{}`",
                        root.id,
                        path.display()
                    ));
                }
            }
        }
        let active_installations = self.database.installations().list_active().await?;
        if !active_installations.is_empty() {
            blockers.push(format!(
                "{} installation(s) are still running",
                active_installations.len()
            ));
        }
        let resumable = self.database.storage_migrations().list_resumable().await?;
        let ids: BTreeSet<String> = resumable
            .into_iter()
            .flat_map(|migration| [migration.source_root_id, migration.target_root_id])
            .collect();
        if ids.contains(&root.id) {
            blockers.push(format!(
                "root `{}` is part of an unfinished relocation",
                root.id
            ));
        }
        Ok(blockers)
    }
}

struct TreeFile {
    path: PathBuf,
    relative: PathBuf,
    size: u64,
}

fn walk_tree(root: &Path) -> Result<(Vec<PathBuf>, Vec<TreeFile>), StorageError> {
    if !root.is_dir() {
        return Err(StorageError::RootUnavailable {
            root: root.display().to_string(),
            reason: "source root does not exist".to_owned(),
        });
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    walk_dir(root, root, 0, &mut dirs, &mut files)?;
    dirs.sort();
    files.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok((dirs, files))
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    depth: usize,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<TreeFile>,
) -> Result<(), StorageError> {
    if depth > 64 {
        return Err(StorageError::Unsupported {
            operation: "relocate".to_owned(),
            reason: "directory tree is deeper than 64 levels".to_owned(),
        });
    }
    let entries = std::fs::read_dir(dir).map_err(|error| StorageError::io(dir, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| StorageError::io(dir, error))?;
        let path = entry.path();
        let metadata =
            std::fs::symlink_metadata(&path).map_err(|error| StorageError::io(&path, error))?;
        if metadata.file_type().is_symlink() {
            return Err(StorageError::Unsupported {
                operation: "relocate".to_owned(),
                reason: format!("symlink at `{}` is not moved", path.display()),
            });
        }
        if metadata.is_dir() {
            let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            dirs.push(relative);
            walk_dir(root, &path, depth + 1, dirs, files)?;
        } else if metadata.is_file() {
            files.push(TreeFile {
                relative: path.strip_prefix(root).unwrap_or(&path).to_path_buf(),
                path,
                size: metadata.len(),
            });
        }
    }
    Ok(())
}

fn count_tree(root: &Path) -> Result<(u64, u64), StorageError> {
    let (_dirs, files) = walk_tree(root)?;
    let bytes = files.iter().map(|file| file.size).sum();
    Ok((files.len() as u64, bytes))
}

fn verify_copied(
    category: StorageCategory,
    relative: &Path,
    source: &Path,
    destination: &Path,
) -> Result<(), StorageError> {
    if let Some(expected) = object_hash(category, relative)? {
        if !verify_file(destination, &expected)? {
            let actual = hash_file(expected.algorithm, destination)?;
            return Err(StorageError::HashMismatch {
                expected: expected.to_string(),
                actual: format!("{}:{actual}", expected.algorithm),
            });
        }
        return Ok(());
    }

    let source_hash = hash_file(HashAlgorithm::Sha256, source)?;
    let destination_hash = hash_file(HashAlgorithm::Sha256, destination)?;
    if source_hash != destination_hash {
        return Err(StorageError::HashMismatch {
            expected: format!("sha256:{source_hash}"),
            actual: format!("sha256:{destination_hash}"),
        });
    }
    Ok(())
}

fn object_hash(
    category: StorageCategory,
    relative: &Path,
) -> Result<Option<ContentHash>, StorageError> {
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let (algorithm, hex) = match (category, parts.as_slice()) {
        (StorageCategory::Objects, [algorithm, prefix, rest]) => {
            let algorithm = match algorithm.as_str() {
                "sha256" => HashAlgorithm::Sha256,
                "sha1" => HashAlgorithm::Sha1,
                _ => return Ok(None),
            };
            (algorithm, format!("{prefix}{rest}"))
        }
        (StorageCategory::Assets, [objects, prefix, rest]) if objects.as_str() == "objects" => {
            (HashAlgorithm::Sha1, format!("{prefix}{rest}"))
        }
        _ => return Ok(None),
    };
    ContentHash::new(algorithm, &hex)
        .map(Some)
        .map_err(|error| StorageError::Corrupt {
            path: relative.to_path_buf(),
            reason: error.to_string(),
        })
}

fn available_space_for(path: &Path) -> Option<u64> {
    let mut current = path;
    loop {
        if current.exists() {
            return fs4::available_space(current).ok();
        }
        current = current.parent()?;
    }
}

fn directory_is_empty(path: &Path) -> Result<bool, StorageError> {
    if !path.is_dir() {
        return Ok(false);
    }
    let mut entries = std::fs::read_dir(path).map_err(|error| StorageError::io(path, error))?;
    Ok(entries.next().is_none())
}

fn relocation_staging_path(target: &Path) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target.file_name().map_or_else(
        || "root".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    parent.join(format!(".{name}.clyro-relocate-{}", short_suffix()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_utils::{now_unix, safe_join};
    use std::sync::Mutex;

    async fn fixture() -> (tempfile::TempDir, Database, Relocator, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_root = dir.path().join("data");
        let config = StorageConfig::default_layout(&data_root).expect("config");
        config.save(&data_root).expect("save");
        let db = Database::open_in_memory().expect("db");
        for root in &config.roots {
            db.storage_roots()
                .upsert(&root.to_record(now_unix()))
                .await
                .expect("root row");
        }
        let relocator = Relocator::new(&data_root, db.clone()).expect("relocator");
        (dir, db, relocator, data_root)
    }

    fn write_object(root: &Path, bytes: &[u8]) -> (String, PathBuf) {
        let hash = launcher_utils::hash_reader(
            HashAlgorithm::Sha256,
            std::io::Cursor::new(bytes.to_vec()),
        )
        .expect("hash");
        let relative = PathBuf::from(format!("sha256/{}/{}", &hash[..2], &hash[2..]));
        let path = safe_join(root, &relative).expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(&path, bytes).expect("write");
        (hash, path)
    }

    #[tokio::test]
    async fn relocation_copies_verifies_switches_and_removes_source() {
        let (dir, db, relocator, data_root) = fixture().await;
        let source = data_root.join("storage/objects");
        let (hash, _) = write_object(&source, b"object bytes");
        db.artifacts()
            .insert(&launcher_db::ArtifactRecord {
                id: "a".to_owned(),
                hash_algorithm: "sha256".to_owned(),
                hash: hash.clone(),
                size: 12,
                storage_root_id: Some("default-objects".to_owned()),
                storage_path: format!("sha256/{}/{}", &hash[..2], &hash[2..]),
                verification_status: launcher_db::VerificationStatus::Verified,
                verified_at: Some(now_unix()),
                created_at: now_unix(),
                last_accessed_at: None,
            })
            .await
            .expect("artifact");

        let target = dir.path().join("moved-objects");
        let request = RelocationRequest {
            source_root_id: "default-objects".to_owned(),
            target_root_id: "moved-objects".to_owned(),
            target_path: target.clone(),
        };
        let plan = relocator.plan(&request).await.expect("plan");
        assert!(plan.is_ready(), "blockers: {:?}", plan.blockers);
        let report = relocator
            .relocate(&plan, &NoopObserver)
            .await
            .expect("relocate");
        assert_eq!(report.files, 1);
        assert!(target.is_dir());
        assert!(!source.exists());
        let config = StorageConfig::load(&data_root).expect("config");
        assert_eq!(
            config.root_by_id("moved-objects").expect("target").path,
            target
        );
        let artifact = db.artifacts().get("a").await.expect("get").expect("row");
        assert_eq!(artifact.storage_root_id.as_deref(), Some("moved-objects"));
    }

    struct CorruptOnCopy {
        relative: PathBuf,
        seen: Mutex<bool>,
    }

    impl RelocationObserver for CorruptOnCopy {
        fn on_event(&self, event: &RelocationEvent) {
            if event.phase == RelocationPhase::Copy
                && event
                    .path
                    .as_ref()
                    .is_some_and(|path| path.ends_with(&self.relative))
                && let Ok(mut seen) = self.seen.lock()
                && !*seen
            {
                *seen = true;
                if let Some(path) = event.path.as_ref() {
                    let _ = std::fs::write(path, b"corrupted after copy");
                }
            }
        }
    }

    #[tokio::test]
    async fn hash_mismatch_rolls_back_the_copy() {
        let (dir, _db, relocator, data_root) = fixture().await;
        let source = data_root.join("storage/objects");
        let (hash, _) = write_object(&source, b"good bytes");
        let target = dir.path().join("moved-objects");
        let request = RelocationRequest {
            source_root_id: "default-objects".to_owned(),
            target_root_id: "moved-objects".to_owned(),
            target_path: target.clone(),
        };
        let plan = relocator.plan(&request).await.expect("plan");
        let relative = format!("sha256/{}/{}", &hash[..2], &hash[2..]);
        let corrupt = CorruptOnCopy {
            relative: PathBuf::from(relative),
            seen: Mutex::new(false),
        };
        let error = relocator
            .relocate(&plan, &corrupt)
            .await
            .expect_err("hash mismatch");
        assert!(matches!(error, StorageError::HashMismatch { .. }));
        assert!(
            source
                .join("sha256")
                .join(&hash[..2])
                .join(&hash[2..])
                .exists(),
            "source must stay"
        );
        assert!(!target.exists(), "target copy must be removed");
        let config = StorageConfig::load(&data_root).expect("config");
        assert!(config.root_by_id("moved-objects").is_none());
        assert!(
            config
                .root_by_id("default-objects")
                .expect("source")
                .enabled
        );
    }

    #[tokio::test]
    async fn relocation_rejects_a_target_inside_the_source() {
        let (_dir, _db, relocator, data_root) = fixture().await;
        let source = data_root.join("storage/objects");
        std::fs::create_dir_all(&source).expect("source");
        let request = RelocationRequest {
            source_root_id: "default-objects".to_owned(),
            target_root_id: "nested".to_owned(),
            target_path: source.join("nested"),
        };
        let error = relocator.plan(&request).await.expect_err("nested target");
        assert!(matches!(error, StorageError::InvalidPath { .. }));
    }

    #[tokio::test]
    async fn concurrent_maintenance_rejects_relocation() {
        let (dir, _db, relocator, data_root) = fixture().await;
        let source = data_root.join("storage/objects");
        std::fs::create_dir_all(&source).expect("source");
        let target = dir.path().join("moved-objects");
        let request = RelocationRequest {
            source_root_id: "default-objects".to_owned(),
            target_root_id: "moved-objects".to_owned(),
            target_path: target,
        };
        let plan = relocator.plan(&request).await.expect("plan");
        let guard = crate::gc::hold_maintenance_lock(&data_root).expect("hold maintenance lock");
        let error = relocator
            .relocate(&plan, &NoopObserver)
            .await
            .expect_err("locked");
        assert!(matches!(error, StorageError::Locked { .. }));
        drop(guard);
    }
}
