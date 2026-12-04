//! Instance manager: create, read, update, clone, move, delete and validate.
//!
//! The on-disk manifest is authoritative; the `instances` row is a derived index
//! written after the manifest. Creation builds the whole directory in a hidden
//! staging directory and renames it into place, so a failed create never leaves
//! a half-instance visible to the UI.
//!
//! Every mutating operation takes an advisory instance lock. Clones take a
//! shared lock on the source and an exclusive lock on the target, which lets two
//! clones read the same source while blocking a concurrent install.

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use launcher_db::{Database, InstanceRecord, InstanceSettingRecord};
use launcher_utils::fs::{
    atomic_write, copy_atomic, create_dir_all, remove_dir_all_retry, unique_temp_name,
};
use launcher_utils::{FileLock, OperationId, TEMP_PREFIX, Timestamp, now_unix};
use serde_json::Value;
use walkdir::WalkDir;

use crate::error::InstanceError;
use crate::events::{DomainEvent, EventContext, EventSink};
use crate::ids::InstanceId;
use crate::manifest::{
    GameSpec, InstanceManifest, LoaderId, LoaderSpec, MemorySpec, PackLink, RuntimeSpec,
    display_name_error,
};
use crate::paths::InstancePaths;
use crate::state::InstanceState;

/// Directory under the data root that holds instance directories.
pub const INSTANCES_DIR: &str = "instances";

/// Directory under the instances root that holds lock files.
pub const LOCKS_DIR: &str = ".locks";

/// Owner namespace used for artifact/runtime references owned by an instance.
pub const OWNER_TYPE_INSTANCE: &str = "instance";

/// Request to create a fresh instance.
#[derive(Debug, Clone)]
pub struct CreateInstanceRequest {
    /// Stable id and directory name.
    pub id: InstanceId,
    /// User-visible name.
    pub name: String,
    /// Game version and channel.
    pub game: GameSpec,
    /// Loader selection.
    pub loader: LoaderSpec,
    /// Java selection.
    pub runtime: RuntimeSpec,
    /// Memory limits.
    pub memory: MemorySpec,
    /// Game directory, relative to the instance root. Defaults to `game`.
    pub game_directory: String,
}

impl CreateInstanceRequest {
    /// A vanilla release-channel instance with sensible defaults.
    pub fn new(id: InstanceId, name: impl Into<String>, game_version: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            game: GameSpec::release(game_version),
            loader: LoaderSpec::vanilla(),
            runtime: RuntimeSpec::default(),
            memory: MemorySpec::default(),
            game_directory: crate::paths::GAME_DIR.to_owned(),
        }
    }
}

/// Mutable metadata fields. The id is never part of an update.
#[derive(Debug, Clone, Default)]
pub struct InstanceMetadataUpdate {
    /// New display name.
    pub name: Option<String>,
    /// New game version/channel.
    pub game: Option<GameSpec>,
    /// New loader.
    pub loader: Option<LoaderSpec>,
    /// New runtime selection.
    pub runtime: Option<RuntimeSpec>,
    /// New memory limits.
    pub memory: Option<MemorySpec>,
}

/// One row in the instance list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceSummary {
    /// Stable id.
    pub id: InstanceId,
    /// Display name.
    pub name: String,
    /// Lifecycle state from the index.
    pub state: InstanceState,
    /// Minecraft version.
    pub game_version: String,
    /// Loader selection.
    pub loader: LoaderSpec,
    /// Live generation.
    pub generation: u64,
    /// Last index update.
    pub updated_at: Timestamp,
    /// Last launch, when known.
    pub last_played_at: Option<Timestamp>,
}

/// Compact status answer for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceStatus {
    /// Stable id.
    pub id: InstanceId,
    /// Lifecycle state.
    pub state: InstanceState,
    /// Live generation.
    pub generation: u64,
    /// Installed and launchable.
    pub ready: bool,
    /// Another operation is expected to be running.
    pub active: bool,
    /// Last launch, when known.
    pub last_played_at: Option<Timestamp>,
}

/// One structural problem found by [`InstanceManager::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    /// What kind of problem it is.
    pub kind: ValidationIssueKind,
    /// Human-readable detail.
    pub detail: String,
}

/// Kinds of structural problems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValidationIssueKind {
    /// The manifest is missing, unparsable or inconsistent with the directory.
    ManifestInvalid,
    /// The game directory does not exist.
    MissingGameDirectory,
    /// A state file is not a JSON object.
    InvalidStateFile,
    /// A symlink was found inside the instance.
    UnexpectedSymlink,
    /// The database has no row for this instance.
    MissingDatabaseRow,
    /// The manifest state and the index state disagree.
    StateMismatch,
    /// The manifest generation and the index generation disagree.
    GenerationMismatch,
    /// An artifact reference points at a missing artifact row or empty path.
    UnresolvedArtifactReference,
    /// The artifact row says its file is missing.
    ArtifactMissing,
    /// An absolute artifact path does not exist on disk.
    ArtifactFileMissing,
    /// Walking the instance directory failed.
    WalkError,
}

impl ValidationIssueKind {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManifestInvalid => "manifest_invalid",
            Self::MissingGameDirectory => "missing_game_directory",
            Self::InvalidStateFile => "invalid_state_file",
            Self::UnexpectedSymlink => "unexpected_symlink",
            Self::MissingDatabaseRow => "missing_database_row",
            Self::StateMismatch => "state_mismatch",
            Self::GenerationMismatch => "generation_mismatch",
            Self::UnresolvedArtifactReference => "unresolved_artifact_reference",
            Self::ArtifactMissing => "artifact_missing",
            Self::ArtifactFileMissing => "artifact_file_missing",
            Self::WalkError => "walk_error",
        }
    }
}

/// Result of a structural validation pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationReport {
    /// Instance that was checked.
    pub instance_id: InstanceId,
    /// Problems found; empty means healthy.
    pub issues: Vec<ValidationIssue>,
}

impl ValidationReport {
    /// True when nothing was found.
    pub fn is_ok(&self) -> bool {
        self.issues.is_empty()
    }

    /// True when at least one issue has the given kind.
    pub fn has(&self, kind: ValidationIssueKind) -> bool {
        self.issues.iter().any(|issue| issue.kind == kind)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockMode {
    Shared,
    Exclusive,
}

/// Owns instance directories and their index rows.
#[derive(Clone)]
pub struct InstanceManager {
    db: Database,
    data_root: PathBuf,
    events: Option<Arc<dyn EventSink>>,
}

impl fmt::Debug for InstanceManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstanceManager")
            .field("data_root", &self.data_root)
            .field("events", &self.events.is_some())
            .finish()
    }
}

impl InstanceManager {
    /// Build a manager over a data root (`<root>/instances/<id>`).
    pub fn new(db: Database, data_root: impl Into<PathBuf>) -> Self {
        Self {
            db,
            data_root: data_root.into(),
            events: None,
        }
    }

    /// Attach the event sink used by the API layer.
    pub fn with_events(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = Some(sink);
        self
    }

    /// Data root this manager writes under.
    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    /// `<data_root>/instances`.
    pub fn instances_root(&self) -> PathBuf {
        self.data_root.join(INSTANCES_DIR)
    }

    /// Database handle.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Paths for one instance.
    pub fn paths(&self, id: &InstanceId) -> Result<InstancePaths, InstanceError> {
        InstancePaths::for_instance(self.instances_root(), id)
    }

    /// Create a new instance atomically.
    pub async fn create(
        &self,
        request: CreateInstanceRequest,
    ) -> Result<InstanceManifest, InstanceError> {
        let id = request.id.clone();
        if let Some(reason) = display_name_error(&request.name) {
            return Err(InstanceError::InvalidName(reason));
        }

        let mut manifest = InstanceManifest::new(
            id.clone(),
            request.name,
            request.game,
            request.loader,
            request.runtime,
            request.memory,
        );
        manifest.paths = crate::manifest::PathsSpec {
            game_directory: request.game_directory,
        };
        manifest
            .validate()
            .map_err(|source| InstanceError::Manifest {
                instance: id.to_string(),
                source,
            })?;

        let operation = OperationId::new();
        let _lock = self.lock(&id, LockMode::Exclusive)?;
        create_dir_all(self.instances_root())?;

        if self.db.instances().get(id.as_str()).await?.is_some() {
            return Err(InstanceError::AlreadyExists { id: id.to_string() });
        }
        let final_paths = self.paths(&id)?;
        if final_paths.root().exists() {
            return Err(InstanceError::AlreadyExists { id: id.to_string() });
        }

        let staging = self.staging_path("create");
        let staging_paths = InstancePaths::at(staging.clone());
        let result = self
            .build_staging_instance(&staging_paths, &manifest)
            .await
            .and_then(|()| self.publish_staging(&staging, final_paths.root()));

        if let Err(error) = result {
            self.cleanup_dir(&staging);
            return Err(error);
        }

        let record = record_for(&manifest, InstanceState::Created);
        if let Err(source) = self.db.instances().insert(&record).await {
            self.cleanup_dir(final_paths.root());
            return Err(if source.is_unique_violation() {
                InstanceError::AlreadyExists { id: id.to_string() }
            } else {
                InstanceError::Database(source)
            });
        }

        self.emit(DomainEvent::InstanceCreated {
            context: EventContext::new(operation).with_instance(id),
            name: manifest.name.clone(),
        });
        Ok(manifest)
    }

    async fn build_staging_instance(
        &self,
        staging: &InstancePaths,
        manifest: &InstanceManifest,
    ) -> Result<(), InstanceError> {
        create_dir_all(staging.root())?;
        staging.ensure_state_dir()?;
        staging.ensure_game_layout(&manifest.paths.game_directory)?;
        let bytes = manifest
            .to_json_vec()
            .map_err(|source| InstanceError::Manifest {
                instance: manifest.id.to_string(),
                source,
            })?;
        atomic_write(staging.manifest(), &bytes)?;
        Ok(())
    }

    fn publish_staging(&self, staging: &Path, destination: &Path) -> Result<(), InstanceError> {
        match std::fs::rename(staging, destination) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(InstanceError::AlreadyExists {
                    id: destination
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                })
            }
            Err(source) => Err(InstanceError::Io {
                path: destination.to_path_buf(),
                source,
            }),
        }
    }

    /// Read the authoritative manifest from disk.
    pub async fn get(&self, id: &InstanceId) -> Result<InstanceManifest, InstanceError> {
        let paths = self.paths(id)?;
        let bytes = match launcher_utils::fs::read(paths.manifest()) {
            Ok(bytes) => bytes,
            Err(launcher_utils::UtilsError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound =>
            {
                return Err(InstanceError::NotFound { id: id.to_string() });
            }
            Err(error) => return Err(InstanceError::Utils(error)),
        };
        let manifest = InstanceManifest::from_json_slice(&bytes).map_err(|source| {
            InstanceError::Manifest {
                instance: id.to_string(),
                source,
            }
        })?;
        if manifest.id != *id {
            return Err(InstanceError::Corrupt {
                instance: id.to_string(),
                reason: format!("manifest id `{}` does not match the directory", manifest.id),
            });
        }
        Ok(manifest)
    }

    /// List the index rows. The list works even when one manifest is broken.
    pub async fn list(&self) -> Result<Vec<InstanceSummary>, InstanceError> {
        let rows = self.db.instances().list().await?;
        rows.into_iter()
            .map(|record| {
                let id = InstanceId::parse(&record.id).map_err(InstanceError::InvalidId)?;
                let loader_id = match record.loader_id.as_deref() {
                    None => LoaderId::Vanilla,
                    Some(value) => {
                        LoaderId::parse(value).map_err(|error| InstanceError::Corrupt {
                            instance: record.id.clone(),
                            reason: error.to_string(),
                        })?
                    }
                };
                Ok(InstanceSummary {
                    id,
                    name: record.name,
                    state: record.state.into(),
                    game_version: record.game_version,
                    loader: LoaderSpec {
                        id: loader_id,
                        version: record.loader_version,
                    },
                    generation: u64::try_from(record.generation).unwrap_or(0),
                    updated_at: Timestamp::from_unix(record.updated_at),
                    last_played_at: record.last_played_at.map(Timestamp::from_unix),
                })
            })
            .collect()
    }

    /// Compact status of one instance.
    pub async fn status(&self, id: &InstanceId) -> Result<InstanceStatus, InstanceError> {
        let record = self
            .db
            .instances()
            .get(id.as_str())
            .await?
            .ok_or_else(|| InstanceError::NotFound { id: id.to_string() })?;
        let state: InstanceState = record.state.into();
        Ok(InstanceStatus {
            id: id.clone(),
            state,
            generation: u64::try_from(record.generation).unwrap_or(0),
            ready: state.is_ready(),
            active: state.is_active(),
            last_played_at: record.last_played_at.map(Timestamp::from_unix),
        })
    }

    /// Update mutable metadata. Changing game or loader on a ready instance
    /// moves it to `Updating` so the install engine knows to run again.
    pub async fn update_metadata(
        &self,
        id: &InstanceId,
        update: InstanceMetadataUpdate,
    ) -> Result<InstanceManifest, InstanceError> {
        let operation = OperationId::new();
        let _lock = self.lock(id, LockMode::Exclusive)?;
        let mut manifest = self.get(id).await?;
        let previous_state = manifest.installation.status;

        if let Some(name) = update.name {
            if let Some(reason) = display_name_error(&name) {
                return Err(InstanceError::InvalidName(reason));
            }
            manifest.name = name;
        }

        let mut install_inputs_changed = false;
        if let Some(game) = update.game {
            if game != manifest.game {
                install_inputs_changed = true;
            }
            manifest.game = game;
        }
        if let Some(loader) = update.loader {
            if loader != manifest.loader {
                install_inputs_changed = true;
            }
            manifest.loader = loader;
        }
        if let Some(runtime) = update.runtime {
            manifest.runtime = runtime;
        }
        if let Some(memory) = update.memory {
            manifest.memory = memory;
        }

        if install_inputs_changed && manifest.installation.status == InstanceState::Ready {
            manifest.installation.status = InstanceState::Ready
                .transition(InstanceState::Updating)
                .map_err(|source| InstanceError::State {
                    instance: id.to_string(),
                    source,
                })?;
        }

        manifest.updated_at = Some(Timestamp::now());
        manifest
            .validate()
            .map_err(|source| InstanceError::Manifest {
                instance: id.to_string(),
                source,
            })?;
        self.write_manifest(&manifest)?;
        self.upsert_from_manifest(&manifest).await?;

        self.emit_state_change(operation, id, previous_state, manifest.installation.status);
        Ok(manifest)
    }

    /// Rename an instance without touching its id or directory.
    pub async fn rename(
        &self,
        id: &InstanceId,
        name: impl Into<String>,
    ) -> Result<InstanceManifest, InstanceError> {
        let manifest = self
            .update_metadata(
                id,
                InstanceMetadataUpdate {
                    name: Some(name.into()),
                    ..InstanceMetadataUpdate::default()
                },
            )
            .await?;
        let operation = OperationId::new();
        self.emit(DomainEvent::InstanceRenamed {
            context: EventContext::new(operation).with_instance(id.clone()),
            name: manifest.name.clone(),
        });
        Ok(manifest)
    }

    /// Set or clear the modpack link.
    pub async fn set_pack(
        &self,
        id: &InstanceId,
        pack: Option<PackLink>,
    ) -> Result<InstanceManifest, InstanceError> {
        let _lock = self.lock(id, LockMode::Exclusive)?;
        let mut manifest = self.get(id).await?;
        manifest.pack = pack;
        manifest.updated_at = Some(Timestamp::now());
        manifest
            .validate()
            .map_err(|source| InstanceError::Manifest {
                instance: id.to_string(),
                source,
            })?;
        self.write_manifest(&manifest)?;
        self.upsert_from_manifest(&manifest).await?;
        Ok(manifest)
    }

    /// Apply a checked lifecycle transition.
    pub async fn set_state(
        &self,
        id: &InstanceId,
        next: InstanceState,
    ) -> Result<InstanceManifest, InstanceError> {
        let operation = OperationId::new();
        let _lock = self.lock(id, LockMode::Exclusive)?;
        let mut manifest = self.get(id).await?;
        let previous = manifest.installation.status;
        manifest.installation.status =
            previous
                .transition(next)
                .map_err(|source| InstanceError::State {
                    instance: id.to_string(),
                    source,
                })?;
        manifest.updated_at = Some(Timestamp::now());
        self.write_manifest(&manifest)?;
        self.upsert_from_manifest(&manifest).await?;
        self.emit_state_change(operation, id, previous, next);
        Ok(manifest)
    }

    /// Clone an instance into a new id. Mutable game data is copied, never
    /// hard-linked; logs, crash reports and temp files are skipped.
    pub async fn clone_instance(
        &self,
        source: &InstanceId,
        target: InstanceId,
        name: Option<String>,
    ) -> Result<InstanceManifest, InstanceError> {
        if source == &target {
            return Err(InstanceError::InvalidRequest(
                "source and target instance ids must differ".to_owned(),
            ));
        }

        let operation = OperationId::new();
        let _locks = self.lock_many(&[
            (source.clone(), LockMode::Shared),
            (target.clone(), LockMode::Exclusive),
        ])?;

        let source_manifest = self.get(source).await?;
        let cloned_name = match name {
            Some(name) => {
                if let Some(reason) = display_name_error(&name) {
                    return Err(InstanceError::InvalidName(reason));
                }
                name
            }
            None => copy_name(&source_manifest.name),
        };

        if self.db.instances().get(target.as_str()).await?.is_some() {
            return Err(InstanceError::AlreadyExists {
                id: target.to_string(),
            });
        }
        let target_paths = self.paths(&target)?;
        if target_paths.root().exists() {
            return Err(InstanceError::AlreadyExists {
                id: target.to_string(),
            });
        }

        let source_paths = self.paths(source)?;
        let staging = self.staging_path("clone");
        let staged_paths = InstancePaths::at(staging.clone());

        let mut manifest = source_manifest;
        manifest.id = target.clone();
        manifest.name = cloned_name;
        manifest.created_at = Timestamp::now();
        manifest.updated_at = Some(manifest.created_at);
        if manifest.installation.status == InstanceState::Locked {
            manifest.installation.status = InstanceState::Incomplete;
        }

        let copy_result = copy_instance_tree(
            source_paths.root(),
            staged_paths.root(),
            &manifest.paths.game_directory,
            &target,
        )
        .and_then(|()| {
            let bytes = manifest
                .to_json_vec()
                .map_err(|source| InstanceError::Manifest {
                    instance: target.to_string(),
                    source,
                })?;
            atomic_write(staged_paths.manifest(), &bytes)?;
            Ok(())
        })
        .and_then(|()| self.publish_staging(&staging, target_paths.root()));

        if let Err(error) = copy_result {
            self.cleanup_dir(&staging);
            return Err(error);
        }

        let state = manifest.installation.status;
        let record = record_for(&manifest, state);
        if let Err(source) = self.db.instances().insert(&record).await {
            self.cleanup_dir(target_paths.root());
            return Err(if source.is_unique_violation() {
                InstanceError::AlreadyExists {
                    id: target.to_string(),
                }
            } else {
                InstanceError::Database(source)
            });
        }

        if let Err(error) = self.copy_index_side_rows(source, &target).await {
            // the directory and row are valid; side rows are recoverable
            tracing::warn!(
                instance = %target,
                error = %error,
                "clone finished but copying index side rows failed"
            );
        }

        self.emit(DomainEvent::InstanceCreated {
            context: EventContext::new(operation).with_instance(target),
            name: manifest.name.clone(),
        });
        Ok(manifest)
    }

    /// Alias for [`Self::clone_instance`].
    pub async fn duplicate(
        &self,
        source: &InstanceId,
        target: InstanceId,
        name: Option<String>,
    ) -> Result<InstanceManifest, InstanceError> {
        self.clone_instance(source, target, name).await
    }

    /// Move an instance to a new id within the instances root.
    ///
    /// The directory is renamed through a staging name; the manifest id and the
    /// index rows move with it. If the index transaction fails the directory is
    /// moved back.
    pub async fn move_instance(
        &self,
        id: &InstanceId,
        new_id: InstanceId,
    ) -> Result<InstanceManifest, InstanceError> {
        if id == &new_id {
            return Err(InstanceError::InvalidRequest(
                "source and target instance ids must differ".to_owned(),
            ));
        }

        let _locks = self.lock_many(&[
            (id.clone(), LockMode::Exclusive),
            (new_id.clone(), LockMode::Exclusive),
        ])?;

        let mut manifest = self.get(id).await?;
        if self.db.instances().get(new_id.as_str()).await?.is_some() {
            return Err(InstanceError::AlreadyExists {
                id: new_id.to_string(),
            });
        }
        let old_paths = self.paths(id)?;
        let new_paths = self.paths(&new_id)?;
        if new_paths.root().exists() {
            return Err(InstanceError::AlreadyExists {
                id: new_id.to_string(),
            });
        }

        let staging = self.staging_path("move");
        move_directory(old_paths.root(), &staging)?;

        manifest.id = new_id.clone();
        manifest.updated_at = Some(Timestamp::now());
        let staged_paths = InstancePaths::at(staging.clone());
        let bytes = manifest
            .to_json_vec()
            .map_err(|source| InstanceError::Manifest {
                instance: new_id.to_string(),
                source,
            })?;
        if let Err(error) = atomic_write(staged_paths.manifest(), &bytes) {
            let _ = move_directory(&staging, old_paths.root());
            return Err(InstanceError::Utils(error));
        }
        if let Err(error) = move_directory(&staging, new_paths.root()) {
            let staged = InstancePaths::at(staging.clone());
            if let Err(rollback_error) = self.rollback_move(&staged, &old_paths, &mut manifest, id)
            {
                tracing::error!(
                    instance = %id,
                    error = %rollback_error,
                    "move rollback failed after the directory could not be published"
                );
            }
            return Err(error);
        }

        if let Err(error) = self.rename_index_rows(id, &new_id).await {
            let rollback = self.rollback_move(&new_paths, &old_paths, &mut manifest, id);
            if let Err(rollback_error) = rollback {
                tracing::error!(
                    instance = %id,
                    target = %new_id,
                    error = %rollback_error,
                    "move rollback failed after an index error"
                );
            }
            return Err(error);
        }

        if let Err(error) = self
            .db
            .instances()
            .set_generation(
                new_id.as_str(),
                i64::try_from(manifest.installation.generation).unwrap_or(0),
                now_unix(),
            )
            .await
        {
            tracing::warn!(instance = %new_id, error = %error, "moved instance but failed to refresh updated_at");
        }
        Ok(manifest)
    }

    fn rollback_move(
        &self,
        new_paths: &InstancePaths,
        old_paths: &InstancePaths,
        manifest: &mut InstanceManifest,
        old_id: &InstanceId,
    ) -> Result<(), InstanceError> {
        let staging = self.staging_path("move-rollback");
        move_directory(new_paths.root(), &staging)?;
        manifest.id = old_id.clone();
        manifest.updated_at = Some(Timestamp::now());
        let bytes = manifest
            .to_json_vec()
            .map_err(|source| InstanceError::Manifest {
                instance: old_id.to_string(),
                source,
            })?;
        atomic_write(staging.join(crate::paths::MANIFEST_FILE), &bytes)?;
        move_directory(&staging, old_paths.root())
    }

    /// Delete an instance directory, its rows, settings and owner references.
    ///
    /// Shared artifacts are never deleted; only the reference rows that point at
    /// them from this instance are removed.
    pub async fn delete(&self, id: &InstanceId) -> Result<bool, InstanceError> {
        let operation = OperationId::new();
        let _lock = self.lock(id, LockMode::Exclusive)?;
        let paths = self.paths(id)?;
        let row_exists = self.db.instances().get(id.as_str()).await?.is_some();
        let dir_exists = paths.root().exists();
        if !row_exists && !dir_exists {
            return Ok(false);
        }

        let tombstone = self.staging_path("delete");
        if dir_exists {
            move_directory(paths.root(), &tombstone)?;
        }

        if let Err(error) = self.db.instances().delete(id.as_str()).await {
            if dir_exists {
                let _ = move_directory(&tombstone, paths.root());
            }
            return Err(InstanceError::Database(error));
        }

        self.cleanup_owner_rows(id).await;
        self.cleanup_dir(&tombstone);

        self.emit(DomainEvent::InstanceDeleted {
            context: EventContext::new(operation).with_instance(id.clone()),
        });
        Ok(true)
    }

    /// Check the instance structure without repairing anything.
    pub async fn validate(&self, id: &InstanceId) -> Result<ValidationReport, InstanceError> {
        let _lock = self.lock(id, LockMode::Shared)?;
        let paths = self.paths(id)?;
        let mut issues = Vec::new();

        let manifest = match self.get(id).await {
            Ok(manifest) => Some(manifest),
            Err(InstanceError::NotFound { .. }) => {
                issues.push(issue(
                    ValidationIssueKind::ManifestInvalid,
                    "instance.json does not exist",
                ));
                None
            }
            Err(error) => {
                issues.push(issue(
                    ValidationIssueKind::ManifestInvalid,
                    error.to_string(),
                ));
                None
            }
        };

        if let Some(manifest) = &manifest {
            match paths.game_dir_for(&manifest.paths.game_directory) {
                Ok(game_dir) => {
                    if !game_dir.is_dir() {
                        issues.push(issue(
                            ValidationIssueKind::MissingGameDirectory,
                            format!("{} is not a directory", game_dir.display()),
                        ));
                    }
                }
                Err(error) => issues.push(issue(
                    ValidationIssueKind::ManifestInvalid,
                    error.to_string(),
                )),
            }

            check_state_file(&paths.installation_state(), &mut issues);
            check_state_file(&paths.runtime_state(), &mut issues);
        }

        for entry in WalkDir::new(paths.root()).follow_links(false) {
            match entry {
                Ok(entry) if entry.file_type().is_symlink() => issues.push(issue(
                    ValidationIssueKind::UnexpectedSymlink,
                    entry.path().display().to_string(),
                )),
                Ok(_) => {}
                Err(error) => issues.push(issue(ValidationIssueKind::WalkError, error.to_string())),
            }
        }

        match self.db.instances().get(id.as_str()).await? {
            None => issues.push(issue(
                ValidationIssueKind::MissingDatabaseRow,
                "no instances row for this directory",
            )),
            Some(record) => {
                if let Some(manifest) = &manifest {
                    let indexed_state: InstanceState = record.state.into();
                    if indexed_state != manifest.installation.status {
                        issues.push(issue(
                            ValidationIssueKind::StateMismatch,
                            format!(
                                "manifest says `{}`, index says `{}`",
                                manifest.installation.status, indexed_state
                            ),
                        ));
                    }
                    let generation = u64::try_from(record.generation).unwrap_or(0);
                    if generation != manifest.installation.generation {
                        issues.push(issue(
                            ValidationIssueKind::GenerationMismatch,
                            format!(
                                "manifest says {}, index says {generation}",
                                manifest.installation.generation
                            ),
                        ));
                    }
                }
            }
        }

        self.check_artifact_references(id, &mut issues).await?;

        Ok(ValidationReport {
            instance_id: id.clone(),
            issues,
        })
    }

    async fn check_artifact_references(
        &self,
        id: &InstanceId,
        issues: &mut Vec<ValidationIssue>,
    ) -> Result<(), InstanceError> {
        let references = self
            .db
            .artifact_references()
            .list_for_owner(OWNER_TYPE_INSTANCE, id.as_str())
            .await?;
        for reference in references {
            match self.db.artifacts().get(&reference.artifact_id).await? {
                None => issues.push(issue(
                    ValidationIssueKind::UnresolvedArtifactReference,
                    format!(
                        "artifact `{}` for purpose `{}` has no row",
                        reference.artifact_id, reference.purpose
                    ),
                )),
                Some(artifact) => {
                    if artifact.storage_path.trim().is_empty() {
                        issues.push(issue(
                            ValidationIssueKind::UnresolvedArtifactReference,
                            format!("artifact `{}` has an empty storage path", artifact.id),
                        ));
                    } else if artifact.verification_status
                        == launcher_db::VerificationStatus::Missing
                    {
                        issues.push(issue(
                            ValidationIssueKind::ArtifactMissing,
                            format!("artifact `{}` is marked missing", artifact.id),
                        ));
                    } else {
                        let path = Path::new(&artifact.storage_path);
                        if path.is_absolute() && !path.exists() {
                            issues.push(issue(
                                ValidationIssueKind::ArtifactFileMissing,
                                path.display().to_string(),
                            ));
                        } else if !path.is_absolute() {
                            match &artifact.storage_root_id {
                                None => issues.push(issue(
                                    ValidationIssueKind::UnresolvedArtifactReference,
                                    format!(
                                        "artifact `{}` has a relative path but no storage root",
                                        artifact.id
                                    ),
                                )),
                                Some(root_id) => {
                                    match self.db.storage_roots().get(root_id).await? {
                                        None => issues.push(issue(
                                            ValidationIssueKind::UnresolvedArtifactReference,
                                            format!(
                                                "artifact `{}` points at missing storage root `{root_id}`",
                                                artifact.id
                                            ),
                                        )),
                                        Some(root) => {
                                            let resolved = Path::new(&root.path).join(path);
                                            if !resolved.exists() {
                                                issues.push(issue(
                                                    ValidationIssueKind::ArtifactFileMissing,
                                                    resolved.display().to_string(),
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn write_manifest(&self, manifest: &InstanceManifest) -> Result<(), InstanceError> {
        let paths = self.paths(&manifest.id)?;
        let bytes = manifest
            .to_json_vec()
            .map_err(|source| InstanceError::Manifest {
                instance: manifest.id.to_string(),
                source,
            })?;
        atomic_write(paths.manifest(), &bytes)?;
        Ok(())
    }

    async fn upsert_from_manifest(&self, manifest: &InstanceManifest) -> Result<(), InstanceError> {
        let mut record = record_for(manifest, manifest.installation.status);
        if let Some(existing) = self.db.instances().get(manifest.id.as_str()).await? {
            record.last_played_at = existing.last_played_at;
        }
        self.db.instances().upsert(&record).await?;
        Ok(())
    }

    async fn copy_index_side_rows(
        &self,
        source: &InstanceId,
        target: &InstanceId,
    ) -> Result<(), InstanceError> {
        let settings = self.db.instance_settings().list(source.as_str()).await?;
        for record in settings {
            let InstanceSettingRecord {
                value_json, key, ..
            } = record;
            self.db
                .instance_settings()
                .put(target.as_str(), &key, &value_json, now_unix())
                .await?;
        }

        if let Some(mut head) = self
            .db
            .instance_installations()
            .get(source.as_str())
            .await?
        {
            head.instance_id = target.to_string();
            head.updated_at = now_unix();
            self.db.instance_installations().upsert(&head).await?;
        }

        let references = self
            .db
            .artifact_references()
            .list_for_owner(OWNER_TYPE_INSTANCE, source.as_str())
            .await?;
        for reference in references {
            self.db
                .artifact_references()
                .add(
                    &reference.artifact_id,
                    OWNER_TYPE_INSTANCE,
                    target.as_str(),
                    &reference.purpose,
                )
                .await?;
        }

        self.copy_runtime_references(source, target).await?;
        Ok(())
    }

    async fn copy_runtime_references(
        &self,
        source: &InstanceId,
        target: &InstanceId,
    ) -> Result<(), InstanceError> {
        for runtime in self.db.runtimes().list().await? {
            let references = self
                .db
                .runtime_references()
                .list_for_runtime(&runtime.id)
                .await?;
            for reference in references.into_iter().filter(|reference| {
                reference.owner_type == OWNER_TYPE_INSTANCE && reference.owner_id == source.as_str()
            }) {
                self.db
                    .runtime_references()
                    .add(
                        &reference.runtime_id,
                        OWNER_TYPE_INSTANCE,
                        target.as_str(),
                        &reference.purpose,
                    )
                    .await?;
            }
        }
        Ok(())
    }

    async fn cleanup_owner_rows(&self, id: &InstanceId) {
        if let Err(error) = self
            .db
            .artifact_references()
            .remove_owner(OWNER_TYPE_INSTANCE, id.as_str())
            .await
        {
            tracing::warn!(instance = %id, error = %error, "failed to drop artifact references");
        }
        if let Err(error) = self
            .db
            .runtime_references()
            .remove_owner(OWNER_TYPE_INSTANCE, id.as_str())
            .await
        {
            tracing::warn!(instance = %id, error = %error, "failed to drop runtime references");
        }
        match self
            .db
            .download_sessions()
            .list_by_owner(OWNER_TYPE_INSTANCE, id.as_str())
            .await
        {
            Ok(sessions) => {
                for session in sessions {
                    if let Err(error) = self.db.download_sessions().delete(&session.id).await {
                        tracing::warn!(
                            instance = %id,
                            session = %session.id,
                            error = %error,
                            "failed to drop download session"
                        );
                    }
                }
            }
            Err(error) => {
                tracing::warn!(instance = %id, error = %error, "failed to list download sessions");
            }
        }
    }

    async fn rename_index_rows(
        &self,
        old: &InstanceId,
        new: &InstanceId,
    ) -> Result<(), InstanceError> {
        let old = old.to_string();
        let new = new.to_string();
        self.db
            .transaction(move |tx| {
                let inserted = tx.execute(
                    "INSERT INTO instances (id, name, game_version, game_channel, loader_id, loader_version, state, generation, created_at, updated_at, last_played_at)
                     SELECT ?2, name, game_version, game_channel, loader_id, loader_version, state, generation, created_at, updated_at, last_played_at
                     FROM instances WHERE id = ?1",
                    [old.as_str(), new.as_str()],
                )?;
                if inserted == 0 {
                    return Err(launcher_db::DbError::InvalidValue {
                        column: "instances",
                        value: old.clone(),
                    });
                }
                for statement in RENAME_ID_STATEMENTS {
                    tx.execute(statement, [old.as_str(), new.as_str()])?;
                }
                tx.execute("DELETE FROM instances WHERE id = ?1", [old.as_str()])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    fn emit_state_change(
        &self,
        operation: OperationId,
        id: &InstanceId,
        from: InstanceState,
        to: InstanceState,
    ) {
        if from == to {
            return;
        }
        self.emit(DomainEvent::InstanceStateChanged {
            context: EventContext::new(operation).with_instance(id.clone()),
            from,
            to,
        });
    }

    fn emit(&self, event: DomainEvent) {
        if let Some(sink) = &self.events {
            sink.publish(event);
        }
    }

    fn staging_path(&self, purpose: &str) -> PathBuf {
        self.instances_root()
            .join(unique_temp_name(&format!("{purpose}-staging")))
    }

    fn cleanup_dir(&self, path: &Path) {
        if let Err(error) = remove_dir_all_retry(path) {
            tracing::warn!(path = %path.display(), error = %error, "failed to clean up staging directory");
        }
    }

    fn lock(&self, id: &InstanceId, mode: LockMode) -> Result<FileLock, InstanceError> {
        let lock_dir = self.instances_root().join(LOCKS_DIR);
        create_dir_all(&lock_dir)?;
        let path = lock_dir.join(format!("{id}.lock"));
        let guard = match mode {
            LockMode::Shared => FileLock::try_acquire_shared(&path)?,
            LockMode::Exclusive => FileLock::try_acquire_exclusive(&path)?,
        };
        guard.ok_or_else(|| InstanceError::Busy { id: id.to_string() })
    }

    fn lock_many(
        &self,
        entries: &[(InstanceId, LockMode)],
    ) -> Result<Vec<FileLock>, InstanceError> {
        let mut sorted: Vec<(InstanceId, LockMode)> = entries.to_vec();
        sorted.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
        let mut guards = Vec::with_capacity(sorted.len());
        for (id, mode) in sorted {
            guards.push(self.lock(&id, mode)?);
        }
        Ok(guards)
    }
}

const RENAME_ID_STATEMENTS: &[&str] = &[
    "UPDATE instance_settings SET instance_id = ?2 WHERE instance_id = ?1",
    "UPDATE instance_installations SET instance_id = ?2 WHERE instance_id = ?1",
    "UPDATE installations SET instance_id = ?2 WHERE instance_id = ?1",
    "UPDATE backup_jobs SET instance_id = ?2 WHERE instance_id = ?1",
    "UPDATE pack_installs SET instance_id = ?2 WHERE instance_id = ?1",
    "UPDATE artifact_references SET owner_id = ?2 WHERE owner_type = 'instance' AND owner_id = ?1",
    "UPDATE runtime_references SET owner_id = ?2 WHERE owner_type = 'instance' AND owner_id = ?1",
    "UPDATE download_sessions SET owner_id = ?2 WHERE owner_type = 'instance' AND owner_id = ?1",
];

fn record_for(manifest: &InstanceManifest, state: InstanceState) -> InstanceRecord {
    let (loader_id, loader_version) = match &manifest.loader.id {
        LoaderId::Vanilla => (None, None),
        other => (
            Some(other.as_str().to_owned()),
            manifest.loader.version.clone(),
        ),
    };
    InstanceRecord {
        id: manifest.id.to_string(),
        name: manifest.name.clone(),
        game_version: manifest.game.version.clone(),
        game_channel: manifest.game.channel.as_str().to_owned(),
        loader_id,
        loader_version,
        state: state.into(),
        generation: i64::try_from(manifest.installation.generation).unwrap_or(0),
        created_at: manifest.created_at.as_unix(),
        updated_at: manifest.updated_at.unwrap_or(manifest.created_at).as_unix(),
        last_played_at: None,
    }
}

fn copy_name(source: &str) -> String {
    let mut name: String = format!("{source} (copy)");
    if name.chars().count() > crate::manifest::MAX_NAME_CHARS {
        name = name
            .chars()
            .take(crate::manifest::MAX_NAME_CHARS)
            .collect::<String>()
            .trim_end()
            .to_owned();
    }
    if name.is_empty() {
        "Copy".to_owned()
    } else {
        name
    }
}

fn copy_instance_tree(
    source: &Path,
    destination: &Path,
    game_directory: &str,
    instance: &InstanceId,
) -> Result<(), InstanceError> {
    create_dir_all(destination)?;
    let excluded: Vec<PathBuf> = ["logs", "crash-reports"]
        .into_iter()
        .map(|name| Path::new(game_directory).join(name))
        .collect();

    let walker = WalkDir::new(source)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Ok(relative) = entry.path().strip_prefix(source) else {
                return false;
            };
            if excluded.iter().any(|path| relative.starts_with(path)) {
                return false;
            }
            let name = entry.file_name().to_string_lossy();
            !(name.starts_with(TEMP_PREFIX) || name.ends_with(".tmp"))
        });

    for entry in walker {
        let entry = entry.map_err(|error| InstanceError::Io {
            path: source.to_path_buf(),
            source: io::Error::other(error.to_string()),
        })?;
        if entry.depth() == 0 {
            continue;
        }
        let relative =
            entry
                .path()
                .strip_prefix(source)
                .map_err(|error| InstanceError::Corrupt {
                    instance: instance.to_string(),
                    reason: error.to_string(),
                })?;
        let target = destination.join(relative);
        let file_type = entry.file_type();
        if file_type.is_symlink() {
            return Err(InstanceError::Corrupt {
                instance: instance.to_string(),
                reason: format!("refusing to clone symlink {}", relative.display()),
            });
        }
        if file_type.is_dir() {
            create_dir_all(&target)?;
        } else if file_type.is_file() {
            copy_atomic(entry.path(), &target)?;
        } else {
            return Err(InstanceError::Corrupt {
                instance: instance.to_string(),
                reason: format!("unsupported file type at {}", relative.display()),
            });
        }
    }
    Ok(())
}

fn move_directory(source: &Path, destination: &Path) -> Result<(), InstanceError> {
    if !source.exists() {
        return Err(InstanceError::NotFound {
            id: source
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        });
    }
    match std::fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            copy_tree_all(source, destination)?;
            verify_trees(source, destination)?;
            remove_dir_all_retry(source)?;
            Ok(())
        }
        Err(source_error) => Err(InstanceError::Io {
            path: destination.to_path_buf(),
            source: source_error,
        }),
    }
}

fn copy_tree_all(source: &Path, destination: &Path) -> Result<(), InstanceError> {
    create_dir_all(destination)?;
    for entry in WalkDir::new(source).follow_links(false) {
        let entry = entry.map_err(|error| InstanceError::Io {
            path: source.to_path_buf(),
            source: io::Error::other(error.to_string()),
        })?;
        if entry.depth() == 0 {
            continue;
        }
        let relative =
            entry
                .path()
                .strip_prefix(source)
                .map_err(|error| InstanceError::Corrupt {
                    instance: String::new(),
                    reason: error.to_string(),
                })?;
        let target = destination.join(relative);
        if entry.file_type().is_symlink() {
            return Err(InstanceError::Corrupt {
                instance: String::new(),
                reason: format!("refusing to copy symlink {}", relative.display()),
            });
        }
        if entry.file_type().is_dir() {
            create_dir_all(&target)?;
        } else if entry.file_type().is_file() {
            copy_atomic(entry.path(), &target)?;
        } else {
            return Err(InstanceError::Corrupt {
                instance: String::new(),
                reason: format!("unsupported file type at {}", relative.display()),
            });
        }
    }
    Ok(())
}

fn verify_trees(source: &Path, destination: &Path) -> Result<(), InstanceError> {
    let source_files = file_sizes(source)?;
    let destination_files = file_sizes(destination)?;
    if source_files != destination_files {
        let missing: BTreeSet<_> = source_files
            .difference(&destination_files)
            .map(|(path, _)| path.display().to_string())
            .collect();
        return Err(InstanceError::Corrupt {
            instance: String::new(),
            reason: format!("copy verification failed, missing {missing:?}"),
        });
    }
    Ok(())
}

fn file_sizes(root: &Path) -> Result<BTreeSet<(PathBuf, u64)>, InstanceError> {
    let mut files = BTreeSet::new();
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = entry.map_err(|error| InstanceError::Io {
            path: root.to_path_buf(),
            source: io::Error::other(error.to_string()),
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .map_err(|error| InstanceError::Corrupt {
                instance: String::new(),
                reason: error.to_string(),
            })?
            .to_path_buf();
        let size = entry
            .metadata()
            .map_err(|error| InstanceError::Io {
                path: entry.path().to_path_buf(),
                source: io::Error::other(error.to_string()),
            })?
            .len();
        files.insert((relative, size));
    }
    Ok(files)
}

fn check_state_file(path: &Path, issues: &mut Vec<ValidationIssue>) {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(_)) => {}
            Ok(_) => issues.push(issue(
                ValidationIssueKind::InvalidStateFile,
                format!("{} is not a JSON object", path.display()),
            )),
            Err(error) => issues.push(issue(
                ValidationIssueKind::InvalidStateFile,
                format!("{}: {error}", path.display()),
            )),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => issues.push(issue(
            ValidationIssueKind::InvalidStateFile,
            format!("{}: {error}", path.display()),
        )),
    }
}

fn issue(kind: ValidationIssueKind, detail: impl Into<String>) -> ValidationIssue {
    ValidationIssue {
        kind,
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::GameChannel;

    fn manager() -> (InstanceManager, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        (InstanceManager::new(db, dir.path()), dir)
    }

    fn request(id: &str) -> CreateInstanceRequest {
        let parsed = InstanceId::parse(id).expect("id");
        CreateInstanceRequest::new(parsed, format!("Instance {id}"), "1.21.1")
    }

    #[tokio::test]
    async fn create_get_list_and_rename() {
        let (manager, _dir) = manager();
        let manifest = manager.create(request("survival")).await.expect("create");
        assert_eq!(manifest.id.as_str(), "survival");
        assert!(manager.paths(&manifest.id).unwrap().manifest().is_file());

        let loaded = manager.get(&manifest.id).await.expect("get");
        assert_eq!(loaded, manifest);

        let list = manager.list().await.expect("list");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, InstanceState::Created);

        let status = manager.status(&manifest.id).await.expect("status");
        assert!(!status.ready);
        assert!(!status.active);

        let renamed = manager
            .rename(&manifest.id, "Survival Hardcore")
            .await
            .expect("rename");
        assert_eq!(renamed.name, "Survival Hardcore");
        assert_eq!(renamed.id, manifest.id);
        assert_eq!(renamed.created_at, manifest.created_at);

        let list = manager.list().await.expect("list");
        assert_eq!(list[0].name, "Survival Hardcore");
    }

    #[tokio::test]
    async fn duplicate_id_is_rejected() {
        let (manager, _dir) = manager();
        manager.create(request("survival")).await.expect("create");
        let error = manager
            .create(request("survival"))
            .await
            .expect_err("duplicate");
        assert!(matches!(error, InstanceError::AlreadyExists { .. }));
    }

    #[tokio::test]
    async fn delete_removes_dir_rows_and_references_but_not_artifacts() {
        let (manager, _dir) = manager();
        let manifest = manager.create(request("survival")).await.expect("create");

        let db = manager.database();
        let artifact_id = "artifact-1";
        db.artifacts()
            .insert(&launcher_db::ArtifactRecord {
                id: artifact_id.to_owned(),
                hash_algorithm: "sha256".to_owned(),
                hash: "a".repeat(64),
                size: 3,
                storage_root_id: None,
                storage_path: "/shared/artifact.jar".to_owned(),
                verification_status: launcher_db::VerificationStatus::Verified,
                verified_at: None,
                created_at: 0,
                last_accessed_at: None,
            })
            .await
            .expect("artifact");
        db.artifact_references()
            .add(
                artifact_id,
                OWNER_TYPE_INSTANCE,
                manifest.id.as_str(),
                "mods",
            )
            .await
            .expect("reference");
        crate::settings::InstanceSettings::default()
            .save(db, &manifest.id)
            .await
            .expect("settings");

        assert!(manager.delete(&manifest.id).await.expect("delete"));
        assert!(!manager.paths(&manifest.id).unwrap().root().exists());
        assert!(manager.get(&manifest.id).await.is_err());
        assert!(
            db.artifacts()
                .get(artifact_id)
                .await
                .expect("get")
                .is_some()
        );
        assert!(
            db.artifact_references()
                .list_for_owner(OWNER_TYPE_INSTANCE, manifest.id.as_str())
                .await
                .expect("refs")
                .is_empty()
        );
        assert!(!manager.delete(&manifest.id).await.expect("idempotent"));
    }

    #[tokio::test]
    async fn clone_copies_mutable_data_and_skips_runtime_noise() {
        let (manager, _dir) = manager();
        let source = manager.create(request("source")).await.expect("create");
        let paths = manager.paths(&source.id).unwrap();
        std::fs::write(paths.mods_dir().join("mod.jar"), b"mod").expect("mod");
        std::fs::write(paths.config_dir().join("config.toml"), b"cfg").expect("cfg");
        std::fs::write(paths.logs_dir().join("latest.log"), b"log").expect("log");
        std::fs::write(paths.crash_reports_dir().join("crash.txt"), b"crash").expect("crash");
        std::fs::write(paths.game_dir().join(".clyro-tmp-x.tmp"), b"tmp").expect("tmp");
        let settings = crate::settings::InstanceSettings {
            java_major: Some(21),
            ..crate::settings::InstanceSettings::default()
        };
        settings
            .save(manager.database(), &source.id)
            .await
            .expect("settings");

        let target = InstanceId::parse("copy").expect("id");
        let clone = manager
            .clone_instance(&source.id, target, None)
            .await
            .expect("clone");
        assert_eq!(clone.id.as_str(), "copy");
        assert_eq!(clone.name, "Instance source (copy)");
        assert!(clone.created_at >= source.created_at);

        let clone_paths = manager.paths(&clone.id).unwrap();
        assert!(clone_paths.mods_dir().join("mod.jar").is_file());
        assert!(clone_paths.config_dir().join("config.toml").is_file());
        assert!(!clone_paths.logs_dir().join("latest.log").exists());
        assert!(!clone_paths.crash_reports_dir().join("crash.txt").exists());
        assert!(!clone_paths.game_dir().join(".clyro-tmp-x.tmp").exists());

        std::fs::write(clone_paths.mods_dir().join("mod.jar"), b"changed").expect("write");
        assert_eq!(
            std::fs::read(paths.mods_dir().join("mod.jar")).expect("read"),
            b"mod"
        );
        assert_eq!(
            crate::settings::InstanceSettings::load(manager.database(), &clone.id)
                .await
                .expect("settings"),
            settings
        );
    }

    #[tokio::test]
    async fn manager_publishes_domain_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::open_in_memory().expect("db");
        let sink = Arc::new(crate::events::BroadcastEventSink::new(16));
        let mut receiver = sink.subscribe();
        let manager = InstanceManager::new(db, dir.path()).with_events(sink);

        let manifest = manager.create(request("events")).await.expect("create");
        let created = receiver.try_recv().expect("created event");
        assert!(matches!(created, DomainEvent::InstanceCreated { .. }));

        manager
            .rename(&manifest.id, "Events")
            .await
            .expect("rename");
        let renamed = receiver.try_recv().expect("renamed event");
        assert!(matches!(renamed, DomainEvent::InstanceRenamed { .. }));
    }

    #[tokio::test]
    async fn concurrent_clones_read_the_same_source() {
        let (manager, _dir) = manager();
        let source = manager
            .create(request("shared-source"))
            .await
            .expect("create");

        let first = manager.clone();
        let second = manager.clone();
        let source_a = source.id.clone();
        let source_b = source.id.clone();
        let target_a = InstanceId::parse("clone-a").expect("id");
        let target_b = InstanceId::parse("clone-b").expect("id");

        let a = tokio::spawn(async move { first.clone_instance(&source_a, target_a, None).await });
        let b = tokio::spawn(async move { second.clone_instance(&source_b, target_b, None).await });
        assert!(a.await.expect("join").is_ok());
        assert!(b.await.expect("join").is_ok());
        assert_eq!(manager.list().await.expect("list").len(), 3);
    }

    #[tokio::test]
    async fn move_changes_id_keeps_files_and_rows() {
        let (manager, _dir) = manager();
        let source = manager.create(request("before")).await.expect("create");
        let paths = manager.paths(&source.id).unwrap();
        std::fs::write(paths.saves_dir().join("world.dat"), b"world").expect("world");
        crate::settings::InstanceSettings::default()
            .save(manager.database(), &source.id)
            .await
            .expect("settings");

        let target = InstanceId::parse("after").expect("id");
        let moved = manager
            .move_instance(&source.id, target.clone())
            .await
            .expect("move");

        assert_eq!(moved.id, target);
        assert!(manager.get(&source.id).await.is_err());
        assert!(manager.get(&target).await.is_ok());
        assert!(!manager.paths(&source.id).unwrap().root().exists());
        assert_eq!(
            std::fs::read(
                manager
                    .paths(&target)
                    .unwrap()
                    .saves_dir()
                    .join("world.dat")
            )
            .expect("read"),
            b"world"
        );
        assert!(
            manager
                .database()
                .instance_settings()
                .get(target.as_str(), crate::settings::SETTINGS_KEY)
                .await
                .expect("settings")
                .is_some()
        );
    }

    #[tokio::test]
    async fn concurrent_create_of_the_same_id_yields_one_instance() {
        let (manager, _dir) = manager();
        let first = manager.clone();
        let second = manager.clone();

        let a = tokio::spawn(async move { first.create(request("race")).await });
        let b = tokio::spawn(async move { second.create(request("race")).await });
        let results = [a.await.expect("join"), b.await.expect("join")];

        let successes = results.iter().filter(|result| result.is_ok()).count();
        assert_eq!(successes, 1);
        for result in &results {
            if let Err(error) = result {
                assert!(
                    matches!(
                        error,
                        InstanceError::AlreadyExists { .. } | InstanceError::Busy { .. }
                    ),
                    "unexpected race error: {error:?}"
                );
            }
        }
        assert_eq!(manager.list().await.expect("list").len(), 1);
    }

    #[tokio::test]
    async fn concurrent_create_of_different_ids_both_succeed() {
        let (manager, _dir) = manager();
        let first = manager.clone();
        let second = manager.clone();
        let a = tokio::spawn(async move { first.create(request("one")).await });
        let b = tokio::spawn(async move { second.create(request("two")).await });
        assert!(a.await.expect("join").is_ok());
        assert!(b.await.expect("join").is_ok());
        assert_eq!(manager.list().await.expect("list").len(), 2);
    }

    #[tokio::test]
    async fn lock_contention_is_a_typed_busy_error() {
        let (manager, _dir) = manager();
        let id = InstanceId::parse("locked").expect("id");
        let guard = manager.lock(&id, LockMode::Exclusive).expect("lock");
        let error = manager.create(request("locked")).await.expect_err("busy");
        assert!(matches!(error, InstanceError::Busy { .. }));
        drop(guard);
        manager
            .create(request("locked"))
            .await
            .expect("after unlock");
    }

    #[tokio::test]
    async fn validate_reports_missing_game_dir_and_bad_manifest() {
        let (manager, _dir) = manager();
        let manifest = manager.create(request("broken")).await.expect("create");
        let paths = manager.paths(&manifest.id).unwrap();
        std::fs::remove_dir_all(paths.game_dir()).expect("remove game");

        let report = manager.validate(&manifest.id).await.expect("validate");
        assert!(report.has(ValidationIssueKind::MissingGameDirectory));

        std::fs::write(paths.manifest(), b"{ not json").expect("break manifest");
        let report = manager.validate(&manifest.id).await.expect("validate");
        assert!(report.has(ValidationIssueKind::ManifestInvalid));
    }

    #[tokio::test]
    async fn validate_flags_symlinks_and_state_mismatch() {
        let (manager, _dir) = manager();
        let manifest = manager.create(request("checked")).await.expect("create");
        let paths = manager.paths(&manifest.id).unwrap();
        std::fs::write(paths.installation_state(), b"[]").expect("state file");

        let report = manager.validate(&manifest.id).await.expect("validate");
        assert!(report.has(ValidationIssueKind::InvalidStateFile));

        #[cfg(windows)]
        let link_result = std::os::windows::fs::symlink_file(
            paths.options_file(),
            paths.game_dir().join("link.txt"),
        );
        #[cfg(unix)]
        let link_result =
            std::os::unix::fs::symlink(paths.options_file(), paths.game_dir().join("link.txt"));
        if link_result.is_ok() {
            let report = manager.validate(&manifest.id).await.expect("validate");
            assert!(report.has(ValidationIssueKind::UnexpectedSymlink));
        }
    }

    #[tokio::test]
    async fn update_to_a_new_game_version_moves_ready_to_updating() {
        let (manager, _dir) = manager();
        let manifest = manager.create(request("upd")).await.expect("create");
        manager
            .set_state(&manifest.id, InstanceState::Resolving)
            .await
            .expect("resolving");
        manager
            .set_state(&manifest.id, InstanceState::Verifying)
            .await
            .expect("verifying");
        manager
            .set_state(&manifest.id, InstanceState::Ready)
            .await
            .expect("ready");

        let updated = manager
            .update_metadata(
                &manifest.id,
                InstanceMetadataUpdate {
                    game: Some(GameSpec {
                        version: "1.21.2".to_owned(),
                        channel: GameChannel::Release,
                    }),
                    ..InstanceMetadataUpdate::default()
                },
            )
            .await
            .expect("update");
        assert_eq!(updated.game.version, "1.21.2");
        assert_eq!(updated.installation.status, InstanceState::Updating);
    }

    #[tokio::test]
    async fn path_traversal_in_names_and_game_dirs_is_rejected() {
        let (manager, _dir) = manager();
        let id = InstanceId::parse("safe").expect("id");
        let error = manager
            .create(CreateInstanceRequest::new(id.clone(), "../evil", "1.21.1"))
            .await
            .expect_err("name");
        assert!(matches!(error, InstanceError::InvalidName(_)));

        let mut trav_request = request("traversal");
        trav_request.game = GameSpec::release("1.21.1");
        let manifest = manager.create(trav_request).await.expect("create");
        let mut bad = manifest.clone();
        bad.paths.game_directory = "../escape".to_owned();
        assert!(bad.validate().is_err());

        let mut bad_request = request("traversal-dir");
        bad_request.game_directory = "../escape".to_owned();
        assert!(manager.create(bad_request).await.is_err());
    }
}
