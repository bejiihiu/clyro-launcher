//! Applying a plan.
//!
//! The executor is deliberately boring: it fetches into a staging directory,
//! verifies size and SHA-256, copies the original into a rollback area, and only
//! then replaces the destination through `launcher-utils`' atomic helpers. A
//! file that is already on the same volume is committed by rename or hardlink,
//! so an unchanged immutable blob costs no extra copy.
//!
//! Everything that changes the instance is recorded in a [`RollbackSnapshot`]
//! before the next action starts. Cancelling between actions (or letting the
//! fetcher cancel) rolls the applied changes back and leaves the instance as it
//! was.
//!
//! The network is not linked here. [`ContentFetcher`] is the seam the download
//! manager and the content store implement later.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use launcher_utils::{
    HashAlgorithm, atomic_replace, atomic_write, canonicalize_within, copy_atomic, create_dir_all,
    file_size, hash_file, read_json, remove_dir_all_retry, remove_file_retry, safe_join,
};
use pack_diff::FileFingerprint;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::SyncError;
use crate::merge::{self, MergeOutcome};
use crate::plan::{ContentSide, SyncAction, SyncActionKind, SyncPlan};

/// Directory inside an instance that holds staging and rollback data when the
/// convenience layout is used.
pub const DEFAULT_SYNC_DIR: &str = ".clyro-sync";

/// Fetches one action's bytes into a destination path.
///
/// A real implementation resolves [`crate::plan::DownloadSpec`] (Modrinth,
/// CurseForge, direct URL, override archive) and delegates to the download
/// manager or the content-addressed store. Tests provide a tiny in-memory
/// implementation. The executor verifies the bytes itself, so a fetcher does not
/// have to report hashes.
#[async_trait]
pub trait ContentFetcher: Send + Sync {
    /// Write the bytes for `action` into `destination`.
    async fn fetch(&self, action: &SyncAction, destination: &Path) -> Result<(), SyncError>;

    /// Return the original bytes for a merge side.
    async fn read(&self, side: ContentSide, action: &SyncAction) -> Result<Vec<u8>, SyncError>;
}

/// A cancellation flag shared between the caller and the executor.
#[derive(Clone, Debug, Default)]
pub struct Cancellation {
    flag: Arc<AtomicBool>,
}

impl Cancellation {
    /// A flag in the "keep going" state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the executor to stop at the next checkpoint.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// True after [`Cancellation::cancel`] was called.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// One file change that was applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedAction {
    /// Instance-relative path.
    pub path: String,
    /// What was done.
    pub kind: SyncActionKind,
    /// Bytes written or removed.
    pub bytes: u64,
}

/// What one run changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionReport {
    /// Identifier of this run.
    pub run_id: String,
    /// Actions that touched the instance.
    pub applied: Vec<AppliedAction>,
    /// Merge actions that could not be resolved cleanly and were left alone.
    pub conflicts: Vec<SyncAction>,
    /// Bytes downloaded or copied into the instance.
    pub bytes_downloaded: u64,
    /// Bytes removed from the instance.
    pub bytes_removed: u64,
    /// Descriptor that can restore the instance.
    pub rollback: RollbackSnapshot,
    /// Where the descriptor was written.
    pub rollback_path: PathBuf,
}

/// Result of a rollback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RollbackReport {
    /// Original files put back.
    pub restored: usize,
    /// Files created by the sync and removed again.
    pub removed: usize,
}

/// Everything needed to undo one run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RollbackSnapshot {
    /// Descriptor schema version.
    pub schema_version: u32,
    /// Run this descriptor belongs to.
    pub run_id: String,
    /// Changes in apply order; restore walks them backwards.
    pub entries: Vec<RollbackEntry>,
}

/// One reversible change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RollbackEntry {
    /// The original file was copied to the rollback area.
    Restored {
        /// Instance-relative path.
        path: String,
        /// Backup path relative to the run directory.
        backup: String,
        /// Size of the original.
        size: u64,
        /// SHA-256 of the original.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    /// The file did not exist before and has to be removed.
    RemoveCreated {
        /// Instance-relative path.
        path: String,
    },
}

/// Applies a plan to one instance directory.
#[derive(Clone, Debug)]
pub struct SyncExecutor {
    instance_root: PathBuf,
    staging_root: PathBuf,
    backup_root: PathBuf,
}

impl SyncExecutor {
    /// Build an executor with explicit staging and rollback roots.
    pub fn new(
        instance_root: impl Into<PathBuf>,
        staging_root: impl Into<PathBuf>,
        backup_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            instance_root: instance_root.into(),
            staging_root: staging_root.into(),
            backup_root: backup_root.into(),
        }
    }

    /// Put staging and rollback under `<instance>/.clyro-sync`.
    ///
    /// The folder is on the snapshot ignore list, so it never becomes part of a
    /// plan. Use [`SyncExecutor::new`] when the launcher keeps its cache
    /// somewhere else.
    pub fn with_layout(instance_root: impl Into<PathBuf>) -> Self {
        let instance_root = instance_root.into();
        let base = instance_root.join(DEFAULT_SYNC_DIR);
        Self {
            instance_root,
            staging_root: base.join("staging"),
            backup_root: base.join("rollback"),
        }
    }

    /// Root that holds every run's rollback descriptor and backups.
    pub fn backup_root(&self) -> &Path {
        &self.backup_root
    }

    /// Load a descriptor written by an earlier run.
    pub fn read_descriptor(&self, run_id: &str) -> Result<RollbackSnapshot, SyncError> {
        let path = self.run_dir(run_id)?.join("rollback.json");
        Ok(read_json(&path)?)
    }

    /// Apply every action in the plan.
    ///
    /// Cancellation is checked before every action; anything already written is
    /// restored, so a cancelled run leaves the instance as it was. A hard error
    /// from a fetch or a filesystem call keeps the rollback descriptor on disk;
    /// call [`SyncExecutor::rollback`] with the returned or loaded snapshot.
    pub async fn execute(
        &self,
        plan: &SyncPlan,
        fetcher: &dyn ContentFetcher,
        cancellation: &Cancellation,
    ) -> Result<ExecutionReport, SyncError> {
        create_dir_all(&self.instance_root)?;
        create_dir_all(&self.staging_root)?;
        create_dir_all(&self.backup_root)?;
        let instance_root = canonicalize_within(&self.instance_root, &self.instance_root)?;

        let run_id = Uuid::new_v4().simple().to_string();
        let run_dir = self.backup_root.join(&run_id);
        let stage_dir = self.staging_root.join(&run_id);
        create_dir_all(&run_dir)?;
        create_dir_all(&stage_dir)?;

        let mut snapshot = RollbackSnapshot {
            schema_version: 1,
            run_id: run_id.clone(),
            entries: Vec::new(),
        };
        self.persist(&run_dir, &snapshot)?;

        let mut report = ExecutionReport {
            run_id: run_id.clone(),
            applied: Vec::new(),
            conflicts: Vec::new(),
            bytes_downloaded: 0,
            bytes_removed: 0,
            rollback: snapshot.clone(),
            rollback_path: run_dir.join("rollback.json"),
        };

        for action in &plan.actions {
            if cancellation.is_cancelled() {
                self.rollback(&snapshot)?;
                cleanup(&stage_dir);
                return Err(SyncError::Cancelled);
            }

            match action.kind {
                SyncActionKind::Skip | SyncActionKind::Keep => {}
                SyncActionKind::Conflict => report.conflicts.push(action.clone()),
                kind if kind.writes()
                    && action.policy.is_user_owned()
                    && !action.explicit_strategy =>
                {
                    self.rollback(&snapshot)?;
                    cleanup(&stage_dir);
                    return Err(SyncError::Unsupported {
                        feature: format!(
                            "refusing to change user-owned `{}` without an explicit strategy",
                            action.path
                        ),
                    });
                }
                SyncActionKind::Delete => {
                    let entry = self.apply_delete(&instance_root, &run_dir, action)?;
                    if let Some(entry) = entry {
                        snapshot.entries.push(entry);
                        self.persist(&run_dir, &snapshot)?;
                    }
                    if let Some(local) = &action.local {
                        report.bytes_removed += local.size;
                    }
                    report.applied.push(AppliedAction {
                        path: action.path.clone(),
                        kind: action.kind,
                        bytes: action.local.as_ref().map_or(0, |local| local.size),
                    });
                }
                SyncActionKind::Download | SyncActionKind::Replace => {
                    let (entry, bytes) = self
                        .apply_write(&instance_root, &run_dir, &stage_dir, action, fetcher)
                        .await?;
                    snapshot.entries.push(entry);
                    self.persist(&run_dir, &snapshot)?;
                    report.bytes_downloaded += bytes;
                    report.applied.push(AppliedAction {
                        path: action.path.clone(),
                        kind: action.kind,
                        bytes,
                    });
                }
                SyncActionKind::Merge => {
                    let outcome = self
                        .apply_merge(&instance_root, &run_dir, action, fetcher, plan)
                        .await?;
                    match outcome {
                        MergeWrite::Written(entry, bytes) => {
                            snapshot.entries.push(entry);
                            self.persist(&run_dir, &snapshot)?;
                            report.bytes_downloaded += bytes;
                            report.applied.push(AppliedAction {
                                path: action.path.clone(),
                                kind: action.kind,
                                bytes,
                            });
                        }
                        MergeWrite::Conflict => report.conflicts.push(action.clone()),
                    }
                }
            }
        }

        report.rollback = snapshot;
        cleanup(&stage_dir);
        Ok(report)
    }

    /// Restore every entry in reverse order.
    pub fn rollback(&self, snapshot: &RollbackSnapshot) -> Result<RollbackReport, SyncError> {
        if snapshot.schema_version != 1 {
            return Err(SyncError::Unsupported {
                feature: format!(
                    "rollback descriptor schema version {}",
                    snapshot.schema_version
                ),
            });
        }
        let instance_root = canonicalize_within(&self.instance_root, &self.instance_root)?;
        let run_dir = self.run_dir(&snapshot.run_id)?;
        let mut report = RollbackReport::default();

        for entry in snapshot.entries.iter().rev() {
            match entry {
                RollbackEntry::Restored {
                    path,
                    backup,
                    size,
                    sha256,
                } => {
                    let destination = self.destination(&instance_root, path)?;
                    let backup_path = safe_join(&run_dir, backup)?;
                    let actual_size =
                        file_size(&backup_path).map_err(|source| SyncError::Rollback {
                            path: path.clone(),
                            detail: source.to_string(),
                        })?;
                    if actual_size != *size {
                        return Err(SyncError::Rollback {
                            path: path.clone(),
                            detail: format!(
                                "backup is {actual_size} bytes, descriptor says {size}"
                            ),
                        });
                    }
                    if let Some(expected) = sha256 {
                        let actual = hash_file(HashAlgorithm::Sha256, &backup_path)?;
                        if actual != *expected {
                            return Err(SyncError::Rollback {
                                path: path.clone(),
                                detail: "backup hash does not match the descriptor".to_owned(),
                            });
                        }
                    }
                    copy_atomic(&backup_path, &destination)?;
                    report.restored += 1;
                }
                RollbackEntry::RemoveCreated { path } => {
                    let destination = self.destination(&instance_root, path)?;
                    remove_file_retry(&destination)?;
                    report.removed += 1;
                }
            }
        }
        Ok(report)
    }

    fn apply_delete(
        &self,
        instance_root: &Path,
        run_dir: &Path,
        action: &SyncAction,
    ) -> Result<Option<RollbackEntry>, SyncError> {
        let destination = self.destination(instance_root, &action.path)?;
        self.verify_current(&destination, action.local.as_ref(), &action.path)?;
        if !destination.is_file() {
            return Ok(None);
        }
        let entry = if action.backup {
            Some(self.backup_file(run_dir, action, &destination)?)
        } else {
            None
        };
        remove_file_retry(&destination)?;
        Ok(entry)
    }

    async fn apply_write(
        &self,
        instance_root: &Path,
        run_dir: &Path,
        stage_dir: &Path,
        action: &SyncAction,
        fetcher: &dyn ContentFetcher,
    ) -> Result<(RollbackEntry, u64), SyncError> {
        let destination = self.destination(instance_root, &action.path)?;
        self.verify_current(&destination, action.local.as_ref(), &action.path)?;
        let spec = action
            .download
            .as_ref()
            .ok_or_else(|| SyncError::Unsupported {
                feature: format!("no download source for `{}`", action.path),
            })?;
        let staged = safe_join(stage_dir, &action.path)?;
        if let Some(parent) = staged.parent() {
            create_dir_all(parent)?;
        }
        fetcher.fetch(action, &staged).await?;
        verify_bytes_file(&staged, spec.size, spec.sha256.as_deref(), &action.path)?;

        if action.kind == SyncActionKind::Replace {
            let entry = self.backup_file(run_dir, action, &destination)?;
            atomic_replace(&staged, &destination)?;
            Ok((entry, spec.size))
        } else {
            commit_new(&staged, &destination, &action.path)?;
            Ok((
                RollbackEntry::RemoveCreated {
                    path: action.path.clone(),
                },
                spec.size,
            ))
        }
    }

    async fn apply_merge(
        &self,
        instance_root: &Path,
        run_dir: &Path,
        action: &SyncAction,
        fetcher: &dyn ContentFetcher,
        plan: &SyncPlan,
    ) -> Result<MergeWrite, SyncError> {
        let merge = action
            .merge
            .as_ref()
            .ok_or_else(|| SyncError::Unsupported {
                feature: format!("merge action without a merge plan for `{}`", action.path),
            })?;
        let destination = self.destination(instance_root, &action.path)?;
        self.verify_current(&destination, action.local.as_ref(), &action.path)?;

        let base = fetcher.read(ContentSide::Base, action).await?;
        let remote = fetcher.read(ContentSide::Remote, action).await?;
        verify_bytes(&base, &merge.base, &action.path)?;
        verify_bytes(&remote, &merge.remote, &action.path)?;
        let local = match merge::read_merge_file(&destination, &plan.merge_limits) {
            Ok(bytes) => bytes,
            Err(SyncError::FileTooLarge { .. }) => return Ok(MergeWrite::Conflict),
            Err(error) => return Err(error),
        };
        verify_bytes(&local, &merge.local, &action.path)?;

        let outcome = merge::three_way(&base, &local, &remote, &plan.merge_limits)?;
        match outcome {
            MergeOutcome::Clean(output) => {
                if let Some(expected) = &action.expected {
                    if expected.size != output.size {
                        return Err(SyncError::SizeMismatch {
                            path: action.path.clone(),
                            expected: expected.size,
                            actual: output.size,
                        });
                    }
                    if let Some(hash) = &expected.sha256 {
                        merge::verify_output(&output, hash)?;
                    }
                }
                let entry = self.backup_file(run_dir, action, &destination)?;
                atomic_write(&destination, output.text.as_bytes())?;
                Ok(MergeWrite::Written(entry, merge.remote.size))
            }
            MergeOutcome::Conflict(_) | MergeOutcome::NeedsDecision(_) => Ok(MergeWrite::Conflict),
        }
    }

    fn backup_file(
        &self,
        run_dir: &Path,
        action: &SyncAction,
        source: &Path,
    ) -> Result<RollbackEntry, SyncError> {
        let backup_path = safe_join(run_dir, &action.path)?;
        copy_atomic(source, &backup_path).map_err(|source| SyncError::Backup {
            path: action.path.clone(),
            detail: source.to_string(),
        })?;
        let size = file_size(&backup_path)?;
        let sha256 = hash_file(HashAlgorithm::Sha256, &backup_path)?;
        if let Some(expected) = &action.local {
            if expected.size != size {
                return Err(SyncError::Backup {
                    path: action.path.clone(),
                    detail: "copied size does not match the plan".to_owned(),
                });
            }
            if let Some(hash) = &expected.sha256
                && *hash != sha256
            {
                return Err(SyncError::Backup {
                    path: action.path.clone(),
                    detail: "copied hash does not match the plan".to_owned(),
                });
            }
        }
        Ok(RollbackEntry::Restored {
            path: action.path.clone(),
            backup: action.path.clone(),
            size,
            sha256: Some(sha256),
        })
    }

    fn destination(&self, instance_root: &Path, path: &str) -> Result<PathBuf, SyncError> {
        let destination = safe_join(instance_root, path)?;
        canonicalize_within(instance_root, &destination)?;
        Ok(destination)
    }

    fn verify_current(
        &self,
        destination: &Path,
        expected: Option<&FileFingerprint>,
        path: &str,
    ) -> Result<(), SyncError> {
        match expected {
            Some(expected) => {
                if !destination.is_file() {
                    return Err(SyncError::StalePlan {
                        path: path.to_owned(),
                        detail: "file is missing but the plan expected it".to_owned(),
                    });
                }
                let actual_size = file_size(destination)?;
                if actual_size != expected.size {
                    return Err(SyncError::StalePlan {
                        path: path.to_owned(),
                        detail: format!(
                            "size is {actual_size} bytes, plan expected {}",
                            expected.size
                        ),
                    });
                }
                if let Some(hash) = &expected.sha256 {
                    let actual = hash_file(HashAlgorithm::Sha256, destination)?;
                    if actual != *hash {
                        return Err(SyncError::StalePlan {
                            path: path.to_owned(),
                            detail: "content hash changed".to_owned(),
                        });
                    }
                }
            }
            None => {
                if destination.exists() {
                    return Err(SyncError::StalePlan {
                        path: path.to_owned(),
                        detail: "file appeared after the plan was made".to_owned(),
                    });
                }
            }
        }
        Ok(())
    }

    fn persist(&self, run_dir: &Path, snapshot: &RollbackSnapshot) -> Result<(), SyncError> {
        launcher_utils::atomic_write_json(run_dir.join("rollback.json"), snapshot)?;
        Ok(())
    }

    fn run_dir(&self, run_id: &str) -> Result<PathBuf, SyncError> {
        let valid = !run_id.is_empty()
            && run_id.len() <= 64
            && run_id.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !valid {
            return Err(SyncError::InvalidPath {
                path: run_id.to_owned(),
                reason: "run id must be short lowercase hex".to_owned(),
            });
        }
        Ok(self.backup_root.join(run_id))
    }
}

enum MergeWrite {
    Written(RollbackEntry, u64),
    Conflict,
}

fn commit_new(staged: &Path, destination: &Path, path: &str) -> Result<(), SyncError> {
    if destination.exists() {
        return Err(SyncError::StalePlan {
            path: path.to_owned(),
            detail: "destination appeared while the file was staged".to_owned(),
        });
    }
    match std::fs::hard_link(staged, destination) {
        Ok(()) => {
            remove_file_retry(staged)?;
            Ok(())
        }
        Err(_) => {
            copy_atomic(staged, destination)?;
            remove_file_retry(staged)?;
            Ok(())
        }
    }
}

fn verify_bytes_file(
    path: &Path,
    size: u64,
    sha256: Option<&str>,
    label: &str,
) -> Result<(), SyncError> {
    let actual_size = file_size(path)?;
    if actual_size != size {
        return Err(SyncError::SizeMismatch {
            path: label.to_owned(),
            expected: size,
            actual: actual_size,
        });
    }
    if let Some(expected) = sha256 {
        let actual = hash_file(HashAlgorithm::Sha256, path)?;
        if actual != expected {
            return Err(SyncError::HashMismatch {
                path: label.to_owned(),
                expected: expected.to_owned(),
                actual,
            });
        }
    }
    Ok(())
}

fn verify_bytes(bytes: &[u8], expected: &FileFingerprint, path: &str) -> Result<(), SyncError> {
    if bytes.len() as u64 != expected.size {
        return Err(SyncError::SizeMismatch {
            path: path.to_owned(),
            expected: expected.size,
            actual: bytes.len() as u64,
        });
    }
    if let Some(hash) = &expected.sha256 {
        let actual = launcher_utils::hash_reader(HashAlgorithm::Sha256, bytes)
            .map_err(|source| SyncError::Hash { source })?;
        if actual != *hash {
            return Err(SyncError::HashMismatch {
                path: path.to_owned(),
                expected: hash.clone(),
                actual,
            });
        }
    }
    Ok(())
}

fn cleanup(path: &Path) {
    if let Err(error) = remove_dir_all_retry(path) {
        tracing::warn!(error = %error, "could not remove sync staging directory");
    }
}

/// A no-op fetcher is not provided on purpose. Tests and the download manager
/// each implement the trait; a silent empty implementation would turn a missing
/// binding into a success path.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{ContentSource, DownloadSpec, MergePlan};
    use pack_core::ArtifactSource;
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::AtomicUsize;

    struct FakeFetcher {
        files: BTreeMap<String, Vec<u8>>,
        reads: BTreeMap<(u8, String), Vec<u8>>,
        cancel_after: Option<(usize, Cancellation)>,
        calls: AtomicUsize,
    }

    impl FakeFetcher {
        fn new(files: &[(&str, &[u8])]) -> Self {
            Self {
                files: files
                    .iter()
                    .map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec()))
                    .collect(),
                reads: BTreeMap::new(),
                cancel_after: None,
                calls: AtomicUsize::new(0),
            }
        }

        fn cancelling_after(mut self, calls: usize, cancellation: Cancellation) -> Self {
            self.cancel_after = Some((calls, cancellation));
            self
        }
    }

    #[async_trait]
    impl ContentFetcher for FakeFetcher {
        async fn fetch(&self, action: &SyncAction, destination: &Path) -> Result<(), SyncError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let bytes = self
                .files
                .get(&action.path)
                .ok_or_else(|| SyncError::Unsupported {
                    feature: format!("no fake bytes for `{}`", action.path),
                })?;
            fs::write(destination, bytes).map_err(|source| SyncError::Io {
                path: destination.to_path_buf(),
                source,
            })?;
            if let Some((after, cancellation)) = &self.cancel_after
                && call >= *after
            {
                cancellation.cancel();
            }
            Ok(())
        }

        async fn read(&self, side: ContentSide, action: &SyncAction) -> Result<Vec<u8>, SyncError> {
            let key = match side {
                ContentSide::Base => 0,
                ContentSide::Local => 1,
                ContentSide::Remote => 2,
            };
            self.reads
                .get(&(key, action.path.clone()))
                .cloned()
                .ok_or_else(|| SyncError::Unsupported {
                    feature: format!("no fake {} bytes for `{}`", side.as_str(), action.path),
                })
        }
    }

    fn hash(bytes: &[u8]) -> String {
        launcher_utils::hash_reader(HashAlgorithm::Sha256, bytes).expect("hash")
    }

    fn fingerprint(bytes: &[u8]) -> FileFingerprint {
        FileFingerprint::new(bytes.len() as u64, Some(hash(bytes)))
    }

    fn download(path: &str, bytes: &[u8]) -> DownloadSpec {
        DownloadSpec {
            source: ContentSource::Artifact {
                source: ArtifactSource::Direct {
                    url: format!("https://example.org/{path}"),
                },
            },
            size: bytes.len() as u64,
            sha256: Some(hash(bytes)),
        }
    }

    fn write_action(
        path: &str,
        kind: SyncActionKind,
        local: Option<FileFingerprint>,
        remote: &[u8],
    ) -> SyncAction {
        SyncAction {
            path: path.to_owned(),
            kind,
            reason: crate::plan::SyncReason::RemoteUpdated,
            policy: pack_core::FilePolicy::Managed,
            strategy: crate::policy::MergeStrategy::Replace,
            explicit_strategy: false,
            local,
            remote: Some(fingerprint(remote)),
            expected: Some(fingerprint(remote)),
            download: Some(download(path, remote)),
            merge: None,
            conflict: None,
            backup: kind == SyncActionKind::Replace,
        }
    }

    fn plan_with(actions: Vec<SyncAction>) -> SyncPlan {
        SyncPlan {
            actions,
            base_lock_digest: None,
            remote_lock_digest: None,
            merge_limits: crate::merge::MergeLimits::default(),
        }
    }

    fn make_executor(dir: &Path) -> SyncExecutor {
        SyncExecutor::new(
            dir.join("instance"),
            dir.join("staging"),
            dir.join("rollback"),
        )
    }

    fn write_instance(dir: &Path, path: &str, bytes: &[u8]) {
        let full = dir.join("instance").join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(full, bytes).expect("write");
    }

    #[tokio::test]
    async fn download_and_replace_apply_then_roll_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let instance = dir.path().join("instance");
        fs::create_dir_all(instance.join("mods")).expect("dirs");
        write_instance(dir.path(), "mods/a.jar", b"old");
        let fetcher = FakeFetcher::new(&[("mods/a.jar", b"new"), ("mods/new.jar", b"added")]);
        let actions = vec![
            write_action(
                "mods/a.jar",
                SyncActionKind::Replace,
                Some(fingerprint(b"old")),
                b"new",
            ),
            write_action("mods/new.jar", SyncActionKind::Download, None, b"added"),
        ];
        let plan = plan_with(actions);
        let executor = make_executor(dir.path());
        let report = executor
            .execute(&plan, &fetcher, &Cancellation::new())
            .await
            .expect("execute");

        assert_eq!(fs::read(instance.join("mods/a.jar")).expect("a"), b"new");
        assert_eq!(
            fs::read(instance.join("mods/new.jar")).expect("new"),
            b"added"
        );
        assert_eq!(report.applied.len(), 2);
        assert_eq!(report.bytes_downloaded, 8);

        let rollback = executor.rollback(&report.rollback).expect("rollback");
        assert_eq!(rollback.restored, 1);
        assert_eq!(rollback.removed, 1);
        assert_eq!(fs::read(instance.join("mods/a.jar")).expect("a"), b"old");
        assert!(!instance.join("mods/new.jar").exists());
    }

    #[tokio::test]
    async fn remote_deletion_keeps_a_backup_and_restores_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("instance/mods")).expect("dirs");
        write_instance(dir.path(), "mods/gone.jar", b"payload");
        let action = SyncAction {
            path: "mods/gone.jar".to_owned(),
            kind: SyncActionKind::Delete,
            reason: crate::plan::SyncReason::RemoteDeleted,
            policy: pack_core::FilePolicy::Managed,
            strategy: crate::policy::MergeStrategy::Replace,
            explicit_strategy: false,
            local: Some(fingerprint(b"payload")),
            remote: None,
            expected: None,
            download: None,
            merge: None,
            conflict: None,
            backup: true,
        };
        let executor = make_executor(dir.path());
        let report = executor
            .execute(
                &plan_with(vec![action]),
                &FakeFetcher::new(&[]),
                &Cancellation::new(),
            )
            .await
            .expect("execute");
        assert!(!dir.path().join("instance/mods/gone.jar").exists());
        assert_eq!(report.bytes_removed, 7);
        assert_eq!(report.rollback.entries.len(), 1);

        executor.rollback(&report.rollback).expect("rollback");
        assert_eq!(
            fs::read(dir.path().join("instance/mods/gone.jar")).expect("restored"),
            b"payload"
        );
    }

    #[tokio::test]
    async fn conflicts_and_keeps_do_not_touch_user_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("instance/saves/World")).expect("dirs");
        write_instance(dir.path(), "saves/World/level.dat", b"mine");
        let action = SyncAction {
            path: "saves/World/level.dat".to_owned(),
            kind: SyncActionKind::Conflict,
            reason: crate::plan::SyncReason::ConflictNeedsDecision,
            policy: pack_core::FilePolicy::UserData,
            strategy: crate::policy::MergeStrategy::KeepLocal,
            explicit_strategy: false,
            local: Some(fingerprint(b"mine")),
            remote: Some(fingerprint(b"theirs")),
            expected: None,
            download: None,
            merge: None,
            conflict: Some(crate::plan::ConflictInfo {
                reason: crate::plan::ConflictReason::PolicyProtected,
                merged: None,
                hunks: 0,
                blocker: None,
            }),
            backup: false,
        };
        let executor = make_executor(dir.path());
        let report = executor
            .execute(
                &plan_with(vec![action]),
                &FakeFetcher::new(&[]),
                &Cancellation::new(),
            )
            .await
            .expect("execute");
        assert_eq!(report.conflicts.len(), 1);
        assert!(report.applied.is_empty());
        assert_eq!(
            fs::read(dir.path().join("instance/saves/World/level.dat")).expect("file"),
            b"mine"
        );
    }

    #[tokio::test]
    async fn executor_refuses_user_owned_writes_without_an_explicit_strategy() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("instance/saves/World")).expect("dirs");
        write_instance(dir.path(), "saves/World/level.dat", b"mine");
        let mut action = write_action(
            "saves/World/level.dat",
            SyncActionKind::Replace,
            Some(fingerprint(b"mine")),
            b"theirs",
        );
        action.policy = pack_core::FilePolicy::UserData;
        action.explicit_strategy = false;
        let executor = make_executor(dir.path());
        let error = executor
            .execute(
                &plan_with(vec![action]),
                &FakeFetcher::new(&[("saves/World/level.dat", b"theirs")]),
                &Cancellation::new(),
            )
            .await
            .expect_err("user data is protected");
        assert!(matches!(error, SyncError::Unsupported { .. }));
        assert_eq!(
            fs::read(dir.path().join("instance/saves/World/level.dat")).expect("file"),
            b"mine"
        );
    }

    #[tokio::test]
    async fn cancellation_rolls_back_what_was_already_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("instance/mods")).expect("dirs");
        write_instance(dir.path(), "mods/a.jar", b"a-old");
        write_instance(dir.path(), "mods/b.jar", b"b-old");
        let cancellation = Cancellation::new();
        let fetcher = FakeFetcher::new(&[("mods/a.jar", b"a-new"), ("mods/b.jar", b"b-new")])
            .cancelling_after(1, cancellation.clone());
        let actions = vec![
            write_action(
                "mods/a.jar",
                SyncActionKind::Replace,
                Some(fingerprint(b"a-old")),
                b"a-new",
            ),
            write_action(
                "mods/b.jar",
                SyncActionKind::Replace,
                Some(fingerprint(b"b-old")),
                b"b-new",
            ),
        ];
        let executor = make_executor(dir.path());
        let error = executor
            .execute(&plan_with(actions), &fetcher, &cancellation)
            .await
            .expect_err("cancelled");
        assert!(matches!(error, SyncError::Cancelled));
        assert_eq!(
            fs::read(dir.path().join("instance/mods/a.jar")).expect("a"),
            b"a-old"
        );
        assert_eq!(
            fs::read(dir.path().join("instance/mods/b.jar")).expect("b"),
            b"b-old"
        );
    }

    #[tokio::test]
    async fn stale_instance_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("instance/mods")).expect("dirs");
        write_instance(dir.path(), "mods/a.jar", b"changed after plan");
        let action = write_action(
            "mods/a.jar",
            SyncActionKind::Replace,
            Some(fingerprint(b"planned")),
            b"new",
        );
        let executor = make_executor(dir.path());
        let error = executor
            .execute(
                &plan_with(vec![action]),
                &FakeFetcher::new(&[("mods/a.jar", b"new")]),
                &Cancellation::new(),
            )
            .await
            .expect_err("stale");
        assert!(matches!(error, SyncError::StalePlan { .. }));
        assert_eq!(
            fs::read(dir.path().join("instance/mods/a.jar")).expect("file"),
            b"changed after plan"
        );
    }

    #[tokio::test]
    async fn clean_merge_is_written_and_conflicting_merge_is_deferred() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("instance/config")).expect("dirs");
        write_instance(dir.path(), "config/a.toml", b"a = 10\nb = 2\nc = 3\n");
        let base = b"a = 1\nb = 2\nc = 3\n";
        let local = b"a = 10\nb = 2\nc = 3\n";
        let remote = b"a = 1\nb = 2\nc = 30\n";
        let action = SyncAction {
            path: "config/a.toml".to_owned(),
            kind: SyncActionKind::Merge,
            reason: crate::plan::SyncReason::MergePending,
            policy: pack_core::FilePolicy::Mergeable,
            strategy: crate::policy::MergeStrategy::ThreeWayMerge,
            explicit_strategy: false,
            local: Some(fingerprint(local)),
            remote: Some(fingerprint(remote)),
            expected: None,
            download: Some(download("config/a.toml", remote)),
            merge: Some(MergePlan {
                base: fingerprint(base),
                local: fingerprint(local),
                remote: fingerprint(remote),
            }),
            conflict: None,
            backup: true,
        };
        let mut fetcher = FakeFetcher::new(&[]);
        fetcher
            .reads
            .insert((0, "config/a.toml".to_owned()), base.to_vec());
        fetcher
            .reads
            .insert((2, "config/a.toml".to_owned()), remote.to_vec());
        let executor = make_executor(dir.path());
        let report = executor
            .execute(&plan_with(vec![action]), &fetcher, &Cancellation::new())
            .await
            .expect("execute");
        assert_eq!(report.conflicts.len(), 0);
        let written =
            fs::read_to_string(dir.path().join("instance/config/a.toml")).expect("merged");
        assert!(written.contains("a = 10"));
        assert!(written.contains("c = 30"));

        // same plan, but both sides changed the same line -> deferred
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("instance/config")).expect("dirs");
        write_instance(dir.path(), "config/a.toml", b"a = 2\n");
        let base = b"a = 1\n";
        let local = b"a = 2\n";
        let remote = b"a = 3\n";
        let action = SyncAction {
            path: "config/a.toml".to_owned(),
            kind: SyncActionKind::Merge,
            reason: crate::plan::SyncReason::MergePending,
            policy: pack_core::FilePolicy::Mergeable,
            strategy: crate::policy::MergeStrategy::ThreeWayMerge,
            explicit_strategy: false,
            local: Some(fingerprint(local)),
            remote: Some(fingerprint(remote)),
            expected: None,
            download: Some(download("config/a.toml", remote)),
            merge: Some(MergePlan {
                base: fingerprint(base),
                local: fingerprint(local),
                remote: fingerprint(remote),
            }),
            conflict: None,
            backup: true,
        };
        let mut fetcher = FakeFetcher::new(&[]);
        fetcher
            .reads
            .insert((0, "config/a.toml".to_owned()), base.to_vec());
        fetcher
            .reads
            .insert((2, "config/a.toml".to_owned()), remote.to_vec());
        let executor = make_executor(dir.path());
        let report = executor
            .execute(&plan_with(vec![action]), &fetcher, &Cancellation::new())
            .await
            .expect("execute");
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(
            fs::read(dir.path().join("instance/config/a.toml")).expect("file"),
            b"a = 2\n"
        );
    }
}
