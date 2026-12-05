//! Staged commits with a persisted rollback descriptor.
//!
//! Storage materializes one file at a time. A pack install moves many files, so
//! it first materializes every verified object into a private staging directory,
//! then commits the whole run file by file. Each target that already existed is
//! moved into a rollback directory and recorded in `rollback.json`. A cancel or
//! an error walks the descriptor backwards, restoring the instance to the state
//! it had before the run.
//!
//! The descriptor is written before each target is replaced, so a crash in the
//! middle of a commit is recoverable by [`rollback_all_pending`].

use std::path::{Path, PathBuf};

use launcher_install::CancelToken;
use launcher_storage::{
    CasStore, MaterializeOptions, OverwriteMode, materialize, materialize_external,
};
use launcher_utils::{
    ContentHash, HashAlgorithm, atomic_write_json, canonicalize_within, read_json,
    remove_dir_all_retry, remove_file_retry, verify_file,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::PackInstallError;

/// Directory under the instance state directory that holds pack install state.
pub(crate) const PACK_STATE_DIR: &str = "pack";
const STAGING_DIR: &str = "staging";
const ROLLBACK_DIR: &str = "rollback";
const DESCRIPTOR_FILE: &str = "rollback.json";

/// Everything needed to undo one staged commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackRollbackDescriptor {
    /// Descriptor schema version.
    pub schema_version: u32,
    /// Run this descriptor belongs to.
    pub run_id: String,
    /// Changes in commit order; restore walks them backwards.
    pub entries: Vec<PackRollbackEntry>,
}

/// One reversible change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PackRollbackEntry {
    /// The target existed and was moved into the rollback directory.
    RestoreBackup {
        /// Game-relative path.
        path: String,
        /// Backup path relative to the run's rollback directory.
        backup: String,
    },
    /// The target did not exist and has to be removed again.
    RemoveCreated {
        /// Game-relative path.
        path: String,
    },
}

/// One staged file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StagedEntry {
    relative: String,
    sha256: String,
}

/// A live staging run.
#[derive(Debug)]
pub struct StagingRun {
    run_id: String,
    game_root: PathBuf,
    staging_dir: PathBuf,
    rollback_dir: PathBuf,
    descriptor: PackRollbackDescriptor,
    entries: Vec<StagedEntry>,
}

impl StagingRun {
    /// Create the run directories under `<instance>/state/pack`.
    pub fn new(
        instance_root: impl AsRef<Path>,
        game_root: impl AsRef<Path>,
    ) -> Result<Self, PackInstallError> {
        let instance_root = instance_root.as_ref();
        let game_root = game_root.as_ref().to_path_buf();
        let run_id = Uuid::new_v4().simple().to_string();
        let base = instance_root.join("state").join(PACK_STATE_DIR);
        let staging_dir = base.join(STAGING_DIR).join(&run_id);
        let rollback_dir = base.join(ROLLBACK_DIR).join(&run_id);
        std::fs::create_dir_all(&staging_dir)
            .map_err(|error| PackInstallError::io(&staging_dir, error))?;
        std::fs::create_dir_all(&rollback_dir)
            .map_err(|error| PackInstallError::io(&rollback_dir, error))?;
        let descriptor = PackRollbackDescriptor {
            schema_version: 1,
            run_id: run_id.clone(),
            entries: Vec::new(),
        };
        write_descriptor(&rollback_dir, &descriptor)?;
        Ok(Self {
            run_id,
            game_root,
            staging_dir,
            rollback_dir,
            descriptor,
            entries: Vec::new(),
        })
    }

    /// Identifier of this run.
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Stage a CAS object under `relative`.
    pub async fn stage_cas(
        &mut self,
        cas: &CasStore,
        sha256: &str,
        relative: &str,
    ) -> Result<(), PackInstallError> {
        let hash = ContentHash::new(HashAlgorithm::Sha256, sha256)?;
        materialize(
            cas,
            &hash,
            &self.staging_dir,
            relative,
            MaterializeOptions {
                overwrite: OverwriteMode::ReplaceDifferent,
                ..MaterializeOptions::default()
            },
        )
        .await?;
        self.entries.push(StagedEntry {
            relative: relative.to_owned(),
            sha256: sha256.to_owned(),
        });
        Ok(())
    }

    /// Stage a local file under `relative`, verifying it against `sha256`.
    pub fn stage_file(
        &mut self,
        source: &Path,
        sha256: &str,
        relative: &str,
    ) -> Result<(), PackInstallError> {
        let hash = ContentHash::new(HashAlgorithm::Sha256, sha256)?;
        materialize_external(
            source,
            &hash,
            &self.staging_dir,
            relative,
            MaterializeOptions {
                overwrite: OverwriteMode::ReplaceDifferent,
                ..MaterializeOptions::default()
            },
        )?;
        self.entries.push(StagedEntry {
            relative: relative.to_owned(),
            sha256: sha256.to_owned(),
        });
        Ok(())
    }

    /// Commit every staged file, recording each change before it is made.
    ///
    /// On cancellation or error the run is rolled back and the original error is
    /// returned. `verify` re-hashes every target after the rename.
    pub async fn commit(
        &mut self,
        cancel: &CancelToken,
        verify: bool,
    ) -> Result<usize, PackInstallError> {
        std::fs::create_dir_all(&self.game_root)
            .map_err(|error| PackInstallError::io(&self.game_root, error))?;
        let game_root = canonicalize_within(&self.game_root, &self.game_root)?;

        for entry in self.entries.clone() {
            if cancel.is_cancelled() {
                self.rollback()?;
                return Err(PackInstallError::Cancelled);
            }
            if let Err(error) = self.commit_one(&game_root, &entry, verify).await {
                let _ = self.rollback();
                return Err(error);
            }
        }
        write_descriptor(&self.rollback_dir, &self.descriptor)?;
        Ok(self.entries.len())
    }

    async fn commit_one(
        &mut self,
        game_root: &Path,
        entry: &StagedEntry,
        verify: bool,
    ) -> Result<(), PackInstallError> {
        let staged = canonicalize_within(&self.staging_dir, &entry.relative)?;
        if !staged.is_file() {
            return Err(PackInstallError::Io {
                path: staged.display().to_string(),
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "staged file is missing"),
            });
        }
        let target = canonicalize_within(game_root, &entry.relative)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| PackInstallError::io(parent, error))?;
        }

        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(PackInstallError::InvalidTarget {
                    target: entry.relative.clone(),
                    detail: "refusing to replace a symlink".to_owned(),
                });
            }
            Ok(metadata) if metadata.is_dir() => {
                return Err(PackInstallError::InvalidTarget {
                    target: entry.relative.clone(),
                    detail: "target is a directory".to_owned(),
                });
            }
            Ok(_) => {
                let backup_rel = entry.relative.clone();
                let backup = self.rollback_dir.join(&backup_rel);
                if let Some(parent) = backup.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|error| PackInstallError::io(parent, error))?;
                }
                if backup.exists() {
                    remove_file_retry(&backup)?;
                }
                std::fs::rename(&target, &backup)
                    .map_err(|error| PackInstallError::io(&target, error))?;
                self.descriptor
                    .entries
                    .push(PackRollbackEntry::RestoreBackup {
                        path: entry.relative.clone(),
                        backup: backup_rel,
                    });
                write_descriptor(&self.rollback_dir, &self.descriptor)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.descriptor
                    .entries
                    .push(PackRollbackEntry::RemoveCreated {
                        path: entry.relative.clone(),
                    });
                write_descriptor(&self.rollback_dir, &self.descriptor)?;
            }
            Err(error) => return Err(PackInstallError::io(&target, error)),
        }

        std::fs::rename(&staged, &target).map_err(|error| PackInstallError::io(&target, error))?;

        if verify {
            let hash = ContentHash::new(HashAlgorithm::Sha256, &entry.sha256)?;
            let actual = verify_file(&target, &hash)?;
            if !actual {
                return Err(PackInstallError::MetadataMismatch {
                    artifact: entry.relative.clone(),
                    detail: "committed file does not match its digest".to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Restore the instance using the descriptor written so far.
    pub fn rollback(&mut self) -> Result<(), PackInstallError> {
        let mut first_error: Option<PackInstallError> = None;
        for entry in self.descriptor.entries.clone().into_iter().rev() {
            let result = match entry {
                PackRollbackEntry::RestoreBackup { path, backup } => {
                    let target = canonicalize_within(&self.game_root, &path)?;
                    // the descriptor is persisted next to the instance, so a
                    // hand-edited `backup` must not be able to point recovery
                    // at a file outside this run's rollback directory
                    let backup = canonicalize_within(&self.rollback_dir, &backup)?;
                    if target.exists() {
                        remove_file_retry(&target)?;
                    }
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|error| PackInstallError::io(parent, error))?;
                    }
                    std::fs::rename(&backup, &target)
                        .map_err(|error| PackInstallError::io(&target, error))
                }
                PackRollbackEntry::RemoveCreated { path } => {
                    let target = canonicalize_within(&self.game_root, &path)?;
                    if target.exists() {
                        remove_file_retry(&target)?;
                    }
                    Ok(())
                }
            };
            if let Err(error) = result
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        let _ = remove_dir_all_retry(&self.staging_dir);
        let _ = remove_dir_all_retry(&self.rollback_dir);
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Drop the staging and rollback directories after a successful run.
    pub fn finish(self) -> Result<(), PackInstallError> {
        remove_dir_all_retry(&self.staging_dir)?;
        remove_dir_all_retry(&self.rollback_dir)?;
        Ok(())
    }
}

/// Roll back every descriptor left under `<instance>/state/pack/rollback`.
///
/// Called at the start of an install/resume so a crash during a previous commit
/// cannot leave half of an old run in place. Returns the number of runs rolled
/// back.
pub fn rollback_all_pending(
    instance_root: impl AsRef<Path>,
    game_root: impl AsRef<Path>,
) -> Result<usize, PackInstallError> {
    let root = instance_root
        .as_ref()
        .join("state")
        .join(PACK_STATE_DIR)
        .join(ROLLBACK_DIR);
    let game_root = game_root.as_ref().to_path_buf();
    if !root.is_dir() {
        return Ok(0);
    }
    let mut rolled_back = 0usize;
    for entry in std::fs::read_dir(&root).map_err(|error| PackInstallError::io(&root, error))? {
        let entry = entry.map_err(|error| PackInstallError::io(&root, error))?;
        if !entry
            .file_type()
            .map_err(|error| PackInstallError::io(entry.path(), error))?
            .is_dir()
        {
            continue;
        }
        let run_dir = entry.path();
        let descriptor_path = run_dir.join(DESCRIPTOR_FILE);
        if !descriptor_path.is_file() {
            continue;
        }
        let descriptor: PackRollbackDescriptor =
            read_json(&descriptor_path).map_err(|error| PackInstallError::ResumeState {
                detail: format!(
                    "cannot read rollback descriptor `{}`: {error}",
                    descriptor_path.display()
                ),
            })?;
        validate_run_id(&descriptor.run_id)?;
        let mut run = StagingRun {
            run_id: descriptor.run_id.clone(),
            game_root: game_root.clone(),
            staging_dir: root
                .parent()
                .map(|base| base.join(STAGING_DIR).join(&descriptor.run_id))
                .unwrap_or_else(|| run_dir.clone()),
            rollback_dir: run_dir.clone(),
            descriptor,
            entries: Vec::new(),
        };
        run.rollback()?;
        rolled_back += 1;
    }
    Ok(rolled_back)
}

fn write_descriptor(
    rollback_dir: &Path,
    descriptor: &PackRollbackDescriptor,
) -> Result<(), PackInstallError> {
    atomic_write_json(rollback_dir.join(DESCRIPTOR_FILE), descriptor)?;
    Ok(())
}

/// A run id is a simple UUID: 32 hex characters. It is used to build a
/// directory path from persisted state, so anything else is corruption.
fn validate_run_id(run_id: &str) -> Result<(), PackInstallError> {
    let valid = run_id.len() == 32 && run_id.bytes().all(|byte| byte.is_ascii_hexdigit());
    if valid {
        Ok(())
    } else {
        Err(PackInstallError::ResumeState {
            detail: format!("rollback descriptor has an invalid run id `{run_id}`"),
        })
    }
}

#[cfg(test)]
mod tests {
    use launcher_db::{Database, StorageCategory};
    use launcher_storage::{StorageConfig, StorageRoot};
    use tempfile::TempDir;

    use super::*;

    async fn cas(root: &TempDir) -> CasStore {
        let database = Database::open(root.path().join("db.sqlite")).expect("db");
        let config = StorageConfig::new(vec![
            StorageRoot::new(
                "objects",
                "objects",
                root.path().join("objects"),
                StorageCategory::Objects,
                0,
            )
            .expect("root"),
        ])
        .expect("config");
        CasStore::new(config, database).expect("cas")
    }

    #[tokio::test]
    async fn commit_replaces_and_rollback_restores() {
        let temp = TempDir::new().expect("temp");
        let cas = cas(&temp).await;
        let original = b"old".to_vec();
        let record = cas
            .put_reader(None, std::io::Cursor::new(b"new".to_vec()))
            .await
            .expect("put");
        let sha256 = record.hash.clone();

        let instance = temp.path().join("instance");
        let game = instance.join("game");
        std::fs::create_dir_all(game.join("mods")).expect("dirs");
        std::fs::write(game.join("mods/a.jar"), &original).expect("write");

        let mut run = StagingRun::new(&instance, &game).expect("run");
        run.stage_cas(&cas, &sha256, "mods/a.jar")
            .await
            .expect("stage");
        run.stage_cas(&cas, &sha256, "mods/b.jar")
            .await
            .expect("stage");
        run.commit(&CancelToken::new(), true).await.expect("commit");
        assert_eq!(
            std::fs::read(game.join("mods/a.jar")).expect("read"),
            b"new"
        );

        let descriptor = read_json::<PackRollbackDescriptor>(
            &instance
                .join("state/pack/rollback")
                .join(run.run_id())
                .join(DESCRIPTOR_FILE),
        )
        .expect("descriptor");
        assert_eq!(descriptor.entries.len(), 2);
    }

    #[tokio::test]
    async fn failure_during_commit_restores_earlier_files() {
        let temp = TempDir::new().expect("temp");
        let cas = cas(&temp).await;
        let record = cas
            .put_reader(None, std::io::Cursor::new(b"new".to_vec()))
            .await
            .expect("put");
        let sha256 = record.hash.clone();

        let instance = temp.path().join("instance");
        let game = instance.join("game");
        std::fs::create_dir_all(game.join("mods/blocked")).expect("dirs");
        std::fs::write(game.join("mods/a.jar"), b"old").expect("write");

        let mut run = StagingRun::new(&instance, &game).expect("run");
        run.stage_cas(&cas, &sha256, "mods/a.jar")
            .await
            .expect("stage");
        run.stage_cas(&cas, &sha256, "mods/blocked")
            .await
            .expect("stage");
        let error = run
            .commit(&CancelToken::new(), true)
            .await
            .expect_err("directory conflict");
        assert!(matches!(error, PackInstallError::InvalidTarget { .. }));
        assert_eq!(
            std::fs::read(game.join("mods/a.jar")).expect("read"),
            b"old"
        );
        assert!(!game.join("mods/b.jar").exists());
    }

    #[tokio::test]
    async fn cancelled_commit_leaves_the_instance_untouched() {
        let temp = TempDir::new().expect("temp");
        let cas = cas(&temp).await;
        let record = cas
            .put_reader(None, std::io::Cursor::new(b"new".to_vec()))
            .await
            .expect("put");
        let instance = temp.path().join("instance");
        let game = instance.join("game");
        std::fs::create_dir_all(game.join("mods")).expect("dirs");
        std::fs::write(game.join("mods/a.jar"), b"old").expect("write");

        let mut run = StagingRun::new(&instance, &game).expect("run");
        run.stage_cas(&cas, &record.hash, "mods/a.jar")
            .await
            .expect("stage");
        let token = CancelToken::new();
        token.cancel();
        let error = run.commit(&token, true).await.expect_err("cancelled");
        assert!(error.is_cancelled());
        assert_eq!(
            std::fs::read(game.join("mods/a.jar")).expect("read"),
            b"old"
        );
    }

    #[tokio::test]
    async fn pending_descriptor_restores_the_original_file() {
        let temp = TempDir::new().expect("temp");
        let cas = cas(&temp).await;
        let record = cas
            .put_reader(None, std::io::Cursor::new(b"new".to_vec()))
            .await
            .expect("put");
        let instance = temp.path().join("instance");
        let game = instance.join("game");
        std::fs::create_dir_all(game.join("mods")).expect("dirs");
        std::fs::write(game.join("mods/a.jar"), b"old").expect("write");

        let mut run = StagingRun::new(&instance, &game).expect("run");
        run.stage_cas(&cas, &record.hash, "mods/a.jar")
            .await
            .expect("stage");
        run.stage_cas(&cas, &record.hash, "mods/b.jar")
            .await
            .expect("stage");
        run.commit(&CancelToken::new(), false)
            .await
            .expect("commit");

        let rolled_back =
            rollback_all_pending(&instance, &game).expect("recover the interrupted run");
        assert_eq!(rolled_back, 1);
        assert_eq!(
            std::fs::read(game.join("mods/a.jar")).expect("read"),
            b"old"
        );
        assert!(!game.join("mods/b.jar").exists());
    }

    #[test]
    fn tampered_run_id_cannot_escape_the_rollback_directory() {
        let temp = TempDir::new().expect("temp");
        let instance = temp.path().join("instance");
        let game = instance.join("game");
        let run_dir = instance.join("state/pack/rollback/run1");
        std::fs::create_dir_all(&run_dir).expect("run dir");
        let victim = instance.join("state/victim");
        std::fs::create_dir_all(&victim).expect("victim");
        std::fs::write(victim.join("keep.txt"), b"keep").expect("write");

        let descriptor = PackRollbackDescriptor {
            schema_version: 1,
            run_id: "../../victim".to_owned(),
            entries: Vec::new(),
        };
        atomic_write_json(run_dir.join(DESCRIPTOR_FILE), &descriptor).expect("descriptor");

        let error = rollback_all_pending(&instance, &game).expect_err("tampered run id");
        assert!(matches!(error, PackInstallError::ResumeState { .. }));
        assert!(
            victim.join("keep.txt").exists(),
            "a tampered run id deleted an outside directory"
        );
    }

    #[test]
    fn tampered_backup_path_cannot_move_a_file_from_outside() {
        let temp = TempDir::new().expect("temp");
        let instance = temp.path().join("instance");
        let game = instance.join("game");
        std::fs::create_dir_all(game.join("mods")).expect("game dir");
        let run_dir = instance.join("state/pack/rollback").join(RUN_ID);
        std::fs::create_dir_all(&run_dir).expect("run dir");
        let victim = instance.join("state/victim.txt");
        std::fs::write(&victim, b"secret").expect("write victim");

        let descriptor = PackRollbackDescriptor {
            schema_version: 1,
            run_id: RUN_ID.to_owned(),
            entries: vec![PackRollbackEntry::RestoreBackup {
                path: "mods/a.jar".to_owned(),
                backup: "../../victim.txt".to_owned(),
            }],
        };
        atomic_write_json(run_dir.join(DESCRIPTOR_FILE), &descriptor).expect("descriptor");

        rollback_all_pending(&instance, &game).expect_err("backup escape");
        assert!(victim.exists(), "a file outside the run was moved");
        assert!(!game.join("mods/a.jar").exists());
    }

    const RUN_ID: &str = "0123456789abcdef0123456789abcdef";
}
