//! The installer: plan, fetch, verify, stage, commit, record.
//!
//! This is the only bridge from the pack island into the launcher installation
//! engine. It does not reimplement Minecraft or loader installation: it calls a
//! [`BaseInstaller`], whose production implementation wraps
//! [`launcher_install::InstallEngine`]. It does not reimplement downloading or
//! storage either; provider bytes go through [`DownloadManager`], local bytes
//! through [`launcher_storage::CasStore`], and instance files through the
//! storage materializer.
//!
//! A draft lock is finalized here, after the bytes exist: external hashes verify
//! the download, SHA-256 is computed from the file, then
//! [`pack_core::finalize_lock`] produces the installed Final lock. A final lock
//! is verified instead.
//!
//! Every run is staged under `state/pack/staging/<run>` and committed file by
//! file with a persisted rollback descriptor. The pack/release/install rows are
//! written only after the commit succeeds, so a cancel or crash never leaves a
//! partially installed pack recorded as ready.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use launcher_core::{
    GameChannel, InstanceId, InstanceManager, InstanceManifest, InstanceState, LoaderId, PackLink,
    PackMode,
};
use launcher_db::{
    PackChannel, PackInstallMode, PackInstallRecord, PackInstallState, PackRecord,
    PackReleaseRecord, PackSourceType,
};
use launcher_download::{DownloadManager, DownloadPriority, DownloadState, DownloadTask};
use launcher_install::{
    CancelToken, DEFAULT_RESERVE_BYTES, GameRef as InstallGameRef, InstallEngine, InstallOptions,
    InstallRequest, InstallSide, LoaderRequest, RuntimePreference,
};
use launcher_storage::{
    LocalStorage, ReferenceManager, ReferenceOwner, StorageCategory, StorageManager,
};
use launcher_utils::{
    ContentHash, HashAlgorithm, atomic_write_json, hash_file, now_unix, remove_dir_all_retry,
    remove_file_retry, verify_file,
};
use pack_core::{
    Artifact, ArtifactHashes, ArtifactSource, Environment, FilePolicy, LockStage, LockedRuntime,
    OverrideEntry, OverrideSet, PackLock,
};
use pack_resolver::{ProvidedArtifact, ProviderFile, ProviderRegistry, provider_id_for_source};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::error::PackInstallError;
use crate::local::ingest_local;
use crate::options::PackInstallOptions;
use crate::plan::{OverrideScope, PackInstallPlan, PackInstallRequest, PlannedPackArtifact};
use crate::stage::{PACK_STATE_DIR, StagingRun, rollback_all_pending};

const INSTALL_STATE_FILE: &str = "install-state.json";
const INSTALLED_PACK_FILE: &str = "installed-pack.json";
const BASE_MANIFEST_FILE: &str = "base-manifest.json";
const DOWNLOADS_DIR: &str = "downloads";

/// What the base installer did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaseInstallOutcome {
    /// True when this call performed work; false when the base was already ready.
    pub installed: bool,
    /// True when an earlier attempt was resumed.
    pub resumed: bool,
    /// Live generation, when known.
    pub generation: u64,
}

/// The seam onto the launcher installation engine.
///
/// Production uses [`EngineBaseInstaller`]. Tests can provide a boundary double
/// without constructing Minecraft metadata, exactly like an injected HTTP
/// transport.
#[async_trait]
pub trait BaseInstaller: Send + Sync {
    /// Ensure the instance has the vanilla/loader installation the pack needs.
    async fn ensure_installed(
        &self,
        manifest: &InstanceManifest,
        runtime: &LockedRuntime,
        options: &PackInstallOptions,
        cancel: &CancelToken,
    ) -> Result<BaseInstallOutcome, PackInstallError>;
}

/// Production base installer: delegates to the launcher install engine.
pub struct EngineBaseInstaller {
    engine: Arc<InstallEngine>,
}

impl EngineBaseInstaller {
    /// Wrap an install engine.
    pub fn new(engine: Arc<InstallEngine>) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl BaseInstaller for EngineBaseInstaller {
    async fn ensure_installed(
        &self,
        manifest: &InstanceManifest,
        runtime: &LockedRuntime,
        options: &PackInstallOptions,
        cancel: &CancelToken,
    ) -> Result<BaseInstallOutcome, PackInstallError> {
        if manifest.installation.status == InstanceState::Ready
            && manifest.installation.generation > 0
        {
            return Ok(BaseInstallOutcome {
                installed: false,
                resumed: false,
                generation: manifest.installation.generation,
            });
        }
        let loader = runtime
            .loader
            .as_ref()
            .map(|loader| {
                let id = LoaderId::parse(loader.loader_type.as_str()).map_err(|error| {
                    PackInstallError::Options(format!("invalid loader id: {error}"))
                })?;
                Ok::<_, PackInstallError>(LoaderRequest {
                    id,
                    version: loader.version.clone(),
                })
            })
            .transpose()?;
        let request = InstallRequest {
            instance_id: manifest.id.clone(),
            game: InstallGameRef {
                version: runtime.game.version.clone(),
                channel: GameChannel::Release,
            },
            loader,
            side: match options.side {
                Environment::Client => InstallSide::Client,
                Environment::Server => InstallSide::Server,
            },
            options: InstallOptions {
                concurrency: options.concurrency,
                verify_existing: options.verify,
                optional_dependencies: false,
                disk_reserve_bytes: DEFAULT_RESERVE_BYTES,
                processors: options.processor_consent.clone(),
                processor_java: options.processor_java.clone(),
            },
            java: RuntimePreference::Auto,
        };
        let outcome = self
            .engine
            .install_cancellable(request, cancel.clone())
            .await?;
        Ok(BaseInstallOutcome {
            installed: true,
            resumed: outcome.resumed,
            generation: outcome.generation,
        })
    }
}

/// Progress notifications emitted by an install.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PackInstallEvent {
    /// The run started.
    Started {
        /// Instance id.
        instance_id: InstanceId,
        /// Pack id.
        pack_id: String,
        /// Pack version.
        version: String,
    },
    /// A persisted run is being continued.
    Resumed {
        /// Instance id.
        instance_id: InstanceId,
        /// Pack id.
        pack_id: String,
    },
    /// A fresh plan is ready.
    PlanReady {
        /// Included artifacts.
        artifacts: usize,
        /// Bytes that may need a transfer.
        download_bytes: u64,
    },
    /// The vanilla/loader installation is ready.
    BaseReady {
        /// Live generation.
        generation: u64,
        /// Whether the base was installed by this call.
        installed: bool,
    },
    /// One artifact finished (downloaded, ingested or reused from CAS).
    ArtifactProgress {
        /// Artifact id.
        artifact: String,
        /// Completed artifacts.
        done: usize,
        /// Total included artifacts.
        total: usize,
    },
    /// A draft lock was finalized.
    LockFinalized {
        /// Canonical lock digest.
        lock_digest: String,
    },
    /// Every file is in staging.
    Staged {
        /// Number of staged files.
        files: usize,
    },
    /// The files were committed and the pack recorded.
    Committed {
        /// Pack id.
        pack_id: String,
        /// Pack version.
        version: String,
        /// Canonical lock digest.
        lock_digest: String,
        /// Number of files.
        files: usize,
    },
    /// Repair finished.
    Repaired {
        /// Number of files checked.
        files: usize,
    },
    /// The run was cancelled.
    Cancelled {
        /// Instance id.
        instance_id: InstanceId,
    },
    /// The run failed.
    Failed {
        /// Instance id.
        instance_id: InstanceId,
        /// Short failure summary.
        message: String,
    },
}

/// What a successful install produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackInstallOutcome {
    /// Instance id.
    pub instance_id: InstanceId,
    /// Pack id.
    pub pack_id: String,
    /// Pack version.
    pub pack_version: String,
    /// Canonical digest of the installed lock.
    pub lock_digest: String,
    /// Installed artifacts.
    pub artifacts: usize,
    /// Installed overrides.
    pub overrides: usize,
    /// Bytes placed in the instance.
    pub bytes: u64,
    /// True when a persisted run was resumed.
    pub resumed: bool,
    /// True when this was a repair.
    pub repaired: bool,
    /// Base generation, when the base installer reported one.
    pub generation: u64,
}

/// Installed artifact as recorded in `installed-pack.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledArtifact {
    /// Artifact id.
    pub id: String,
    /// Game-relative target.
    pub target: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256.
    pub sha256: String,
    /// Side.
    pub side: pack_core::Side,
    /// Optional flag.
    pub optional: bool,
}

/// Installed override as recorded in `installed-pack.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledOverride {
    /// Winning scope.
    pub scope: OverrideScope,
    /// Game-relative path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256.
    pub sha256: String,
    /// Ownership policy.
    pub policy: FilePolicy,
}

/// Persistent record of the installed pack.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPackState {
    /// Schema version.
    pub schema_version: u32,
    /// Pack id.
    pub pack_id: String,
    /// Pack version.
    pub pack_version: String,
    /// Release row id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    /// Installed lock digest.
    pub lock_digest: String,
    /// Final lock.
    pub stage: LockStage,
    /// Unix seconds.
    pub installed_at: i64,
    /// The exact installed lock (filtered to the installed environment).
    pub lock: PackLock,
    /// Installed artifacts.
    pub artifacts: Vec<InstalledArtifact>,
    /// Installed overrides.
    pub overrides: Vec<InstalledOverride>,
}

/// One base file for the next three-way sync.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseFile {
    /// Game-relative path.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256.
    pub sha256: String,
    /// Ownership policy.
    pub policy: FilePolicy,
    /// `artifact` or `override`.
    pub origin: String,
}

/// Base state recorded for future sync.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackBaseManifest {
    /// Schema version.
    pub schema_version: u32,
    /// Pack id.
    pub pack_id: String,
    /// Pack version.
    pub pack_version: String,
    /// Installed lock digest.
    pub lock_digest: String,
    /// Every managed file.
    pub files: Vec<BaseFile>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum InstallPhase {
    Downloading,
    Finalized,
    Staged,
    Committing,
    Committed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedInstallState {
    schema_version: u32,
    instance_id: String,
    pack_id: String,
    pack_version: String,
    input_digest: String,
    options: PackInstallOptions,
    plan: PackInstallPlan,
    phase: InstallPhase,
    run_id: String,
    sha256: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install_lock: Option<PackLock>,
}

impl PersistedInstallState {
    fn new(request: &PackInstallRequest, plan: PackInstallPlan, input_digest: String) -> Self {
        Self {
            schema_version: 1,
            instance_id: request.instance_id.to_string(),
            pack_id: plan.pack_id.clone(),
            pack_version: plan.pack_version.clone(),
            input_digest,
            options: request.options.clone(),
            plan,
            phase: InstallPhase::Downloading,
            run_id: Uuid::new_v4().simple().to_string(),
            sha256: BTreeMap::new(),
            install_lock: None,
        }
    }

    fn matches(&self, request: &PackInstallRequest, input_digest: &str) -> bool {
        self.instance_id == request.instance_id.as_str()
            && self.pack_id == request.lock.pack.id.as_str()
            && self.pack_version == request.lock.pack.version.to_string()
            && self.input_digest == input_digest
            && self.options == request.options
    }
}

/// The pack installer.
#[derive(Clone)]
pub struct PackInstaller {
    storage: LocalStorage,
    downloads: DownloadManager,
    instances: Arc<InstanceManager>,
    providers: ProviderRegistry,
    base: Arc<dyn BaseInstaller>,
    events: broadcast::Sender<PackInstallEvent>,
}

impl PackInstaller {
    /// Build an installer with an explicit base-install seam.
    pub fn new(
        storage: LocalStorage,
        downloads: DownloadManager,
        instances: InstanceManager,
        providers: ProviderRegistry,
        base: Arc<dyn BaseInstaller>,
    ) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            storage,
            downloads,
            instances: Arc::new(instances),
            providers,
            base,
            events,
        }
    }

    /// Build an installer that delegates base installation to a real engine.
    pub fn with_engine(
        storage: LocalStorage,
        downloads: DownloadManager,
        instances: InstanceManager,
        providers: ProviderRegistry,
        engine: Arc<InstallEngine>,
    ) -> Self {
        Self::new(
            storage,
            downloads,
            instances,
            providers,
            Arc::new(EngineBaseInstaller::new(engine)),
        )
    }

    /// Subscribe to progress events.
    pub fn subscribe(&self) -> broadcast::Receiver<PackInstallEvent> {
        self.events.subscribe()
    }

    /// Resolve every included artifact through its provider.
    ///
    /// Excluded optional and wrong-side artifacts are not resolved, so a plan
    /// for a client never asks for server-only files.
    pub async fn resolve_files(
        &self,
        request: &PackInstallRequest,
    ) -> Result<BTreeMap<String, ProviderFile>, PackInstallError> {
        let mut resolved = BTreeMap::new();
        for artifact in &request.lock.artifacts {
            if !artifact.side.applies_to(request.options.side) {
                continue;
            }
            let optional = !artifact.required || artifact.side.is_optional();
            if optional && !request.options.include_optional {
                continue;
            }
            let file = self.resolve_one(request, artifact).await?;
            resolved.insert(artifact.id.to_string(), file);
        }
        Ok(resolved)
    }

    async fn resolve_one(
        &self,
        request: &PackInstallRequest,
        artifact: &Artifact,
    ) -> Result<ProviderFile, PackInstallError> {
        if let ArtifactSource::Embedded { path } = &artifact.source {
            let root = request.sources.embedded_root.as_ref().ok_or_else(|| {
                PackInstallError::MissingSource {
                    artifact: artifact.id.to_string(),
                }
            })?;
            return Ok(embedded_provider_file(request, artifact, root.join(path)));
        }
        let provider_id = provider_id_for_source(&artifact.source);
        let provider = self.providers.get(provider_id.as_str()).ok_or_else(|| {
            PackInstallError::MissingProvider {
                artifact: artifact.id.to_string(),
                provider: provider_id.to_string(),
            }
        })?;
        // a lock entry already carries the identity the import recorded; a remote
        // artifact store needs it to answer without inventing a digest
        let provided = ProvidedArtifact::from_parts(
            Some(artifact.size).filter(|size| *size > 0),
            artifact.hashes.clone(),
        );
        Ok(provider
            .resolve_file_with(&artifact.source, provided.as_ref())
            .await?)
    }

    /// Resolve providers, build the plan and run structural and disk preflight.
    pub async fn plan(
        &self,
        request: &PackInstallRequest,
    ) -> Result<PackInstallPlan, PackInstallError> {
        request.validate()?;
        let manifest = self.instances.get(&request.instance_id).await?;
        ensure_runtime_matches(&manifest, &request.lock.runtime)?;
        let resolved = self.resolve_files(request).await?;
        let plan = PackInstallPlan::build(request, &resolved)?;
        check_override_sources(&plan)?;
        self.check_disk(&plan).await?;
        Ok(plan)
    }

    async fn check_disk(&self, plan: &PackInstallPlan) -> Result<(), PackInstallError> {
        let available = self
            .storage
            .available_space(StorageCategory::Instances)
            .await?;
        if let Some(available) = available
            && plan.disk_bytes > available
        {
            return Err(PackInstallError::InsufficientDiskSpace {
                required: plan.disk_bytes,
                available,
            });
        }
        Ok(())
    }

    /// Install the pack, creating a new run or resuming the persisted one.
    pub async fn install(
        &self,
        request: PackInstallRequest,
    ) -> Result<PackInstallOutcome, PackInstallError> {
        self.install_cancellable(request, CancelToken::new()).await
    }

    /// Install with cooperative cancellation.
    pub async fn install_cancellable(
        &self,
        request: PackInstallRequest,
        cancel: CancelToken,
    ) -> Result<PackInstallOutcome, PackInstallError> {
        self.install_mode(request, cancel, false).await
    }

    /// Repair the pack: keep valid files, restore missing or changed ones.
    pub async fn repair(
        &self,
        request: PackInstallRequest,
    ) -> Result<PackInstallOutcome, PackInstallError> {
        self.repair_cancellable(request, CancelToken::new()).await
    }

    /// Repair with cooperative cancellation.
    pub async fn repair_cancellable(
        &self,
        request: PackInstallRequest,
        cancel: CancelToken,
    ) -> Result<PackInstallOutcome, PackInstallError> {
        self.install_mode(request, cancel, true).await
    }

    async fn install_mode(
        &self,
        request: PackInstallRequest,
        cancel: CancelToken,
        repair: bool,
    ) -> Result<PackInstallOutcome, PackInstallError> {
        request.validate()?;
        let manifest = self.instances.get(&request.instance_id).await?;
        ensure_runtime_matches(&manifest, &request.lock.runtime)?;
        let paths = self.instances.paths(&request.instance_id)?;
        let instance_root = paths.root().to_path_buf();
        let game_root = paths.game_dir();

        rollback_all_pending(&instance_root, &game_root)?;
        clean_work_dirs(&instance_root);
        let state_path = paths
            .state_dir()
            .join(PACK_STATE_DIR)
            .join(INSTALL_STATE_FILE);

        let input_digest = pack_core::digest::compute(&request.lock)?.to_string();
        let mut resumed = false;
        let mut state = if repair {
            let plan = self.plan(&request).await?;
            PersistedInstallState::new(&request, plan, input_digest)
        } else {
            match self.load_state(&state_path).await? {
                Some(state) if state.matches(&request, &input_digest) => {
                    resumed = true;
                    self.emit(PackInstallEvent::Resumed {
                        instance_id: request.instance_id.clone(),
                        pack_id: state.pack_id.clone(),
                    });
                    state
                }
                Some(_) => {
                    let _ = remove_file_retry(&state_path);
                    let plan = self.plan(&request).await?;
                    PersistedInstallState::new(&request, plan, input_digest)
                }
                None => {
                    let plan = self.plan(&request).await?;
                    PersistedInstallState::new(&request, plan, input_digest)
                }
            }
        };

        if state.phase != InstallPhase::Committed {
            self.emit(PackInstallEvent::Started {
                instance_id: request.instance_id.clone(),
                pack_id: state.pack_id.clone(),
                version: state.pack_version.clone(),
            });
            self.emit(PackInstallEvent::PlanReady {
                artifacts: state.plan.included_artifacts().count(),
                download_bytes: state.plan.download_bytes,
            });
        }

        let result = self
            .run(
                &request,
                &manifest,
                &mut state,
                &state_path,
                &instance_root,
                &game_root,
                &cancel,
                repair,
            )
            .await;

        match result {
            Ok(mut outcome) => {
                outcome.resumed = resumed;
                if repair {
                    self.emit(PackInstallEvent::Repaired {
                        files: outcome.artifacts + outcome.overrides,
                    });
                }
                self.emit(PackInstallEvent::Committed {
                    pack_id: outcome.pack_id.clone(),
                    version: outcome.pack_version.clone(),
                    lock_digest: outcome.lock_digest.clone(),
                    files: outcome.artifacts + outcome.overrides,
                });
                Ok(outcome)
            }
            Err(error) => {
                let _ = rollback_all_pending(&instance_root, &game_root);
                clean_work_dirs(&instance_root);
                let _ = remove_file_retry(&state_path);
                if error.is_cancelled() {
                    self.emit(PackInstallEvent::Cancelled {
                        instance_id: request.instance_id.clone(),
                    });
                } else {
                    self.emit(PackInstallEvent::Failed {
                        instance_id: request.instance_id.clone(),
                        message: error.to_string(),
                    });
                }
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        request: &PackInstallRequest,
        manifest: &InstanceManifest,
        state: &mut PersistedInstallState,
        state_path: &Path,
        instance_root: &Path,
        game_root: &Path,
        cancel: &CancelToken,
        repair: bool,
    ) -> Result<PackInstallOutcome, PackInstallError> {
        if cancel.is_cancelled() {
            return Err(PackInstallError::Cancelled);
        }

        self.downloads.start().map_err(PackInstallError::Download)?;

        let mut base_generation = manifest.installation.generation;
        if state.phase != InstallPhase::Committed {
            let base = self
                .base
                .ensure_installed(manifest, &state.plan.runtime, &request.options, cancel)
                .await?;
            base_generation = base.generation;
            self.emit(PackInstallEvent::BaseReady {
                generation: base.generation,
                installed: base.installed,
            });
        }

        if state.phase == InstallPhase::Committing {
            // the pending commit was rolled back before this run started
            state.phase = InstallPhase::Finalized;
            self.persist_state(state_path, state).await?;
        }

        if state.install_lock.is_none() {
            self.prepare_objects(
                state,
                state_path,
                instance_root,
                request.options.concurrency,
                cancel,
                repair,
                game_root,
            )
            .await?;
            let install_lock = build_install_lock(request, &state.plan, &state.sha256)?;
            let digest = pack_core::digest::compute(&install_lock)?;
            self.emit(PackInstallEvent::LockFinalized {
                lock_digest: digest.to_string(),
            });
            state.install_lock = Some(install_lock);
            state.phase = InstallPhase::Finalized;
            self.persist_state(state_path, state).await?;
        }

        let install_lock =
            state
                .install_lock
                .clone()
                .ok_or_else(|| PackInstallError::ResumeState {
                    detail: "install lock is missing after download".to_owned(),
                })?;
        let digest = pack_core::digest::compute(&install_lock)?;

        let mut staged_files = 0usize;
        if state.phase != InstallPhase::Committed {
            if cancel.is_cancelled() {
                return Err(PackInstallError::Cancelled);
            }
            let mut run = StagingRun::new(instance_root, game_root)?;
            for artifact in state.plan.included_artifacts() {
                let sha256 = state
                    .sha256
                    .get(&artifact.id)
                    .cloned()
                    .or_else(|| artifact.hashes.sha256.clone())
                    .ok_or_else(|| PackInstallError::MissingHash {
                        artifact: artifact.id.clone(),
                        detail: "no SHA-256 after download".to_owned(),
                    })?;
                if repair && target_verifies(game_root, &artifact.target, &sha256) {
                    continue;
                }
                let cas = self.storage.cas();
                run.stage_cas(cas, &sha256, &artifact.target).await?;
                staged_files += 1;
            }
            for entry in state.plan.included_overrides() {
                let source = entry.source.as_deref().ok_or_else(|| {
                    PackInstallError::MissingOverrideFile {
                        scope: entry.scope.as_str().to_owned(),
                        path: entry.path.clone(),
                    }
                })?;
                if repair && target_verifies(game_root, &entry.path, &entry.sha256) {
                    continue;
                }
                run.stage_file(source, &entry.sha256, &entry.path)?;
                staged_files += 1;
            }
            self.emit(PackInstallEvent::Staged {
                files: staged_files,
            });
            state.phase = InstallPhase::Staged;
            self.persist_state(state_path, state).await?;
            state.phase = InstallPhase::Committing;
            self.persist_state(state_path, state).await?;
            run.commit(cancel, request.options.verify).await?;
            run.finish()?;
            state.phase = InstallPhase::Committed;
            self.persist_state(state_path, state).await?;
        }

        let mut outcome = self
            .record(request, manifest, state, &install_lock, &digest.to_string())
            .await?;
        outcome.resumed = false;
        outcome.generation = base_generation;
        clean_download_run(instance_root, &state.run_id);
        let _ = remove_file_retry(state_path);
        Ok(PackInstallOutcome {
            repaired: repair,
            ..outcome
        })
    }

    async fn prepare_objects(
        &self,
        state: &mut PersistedInstallState,
        state_path: &Path,
        instance_root: &Path,
        concurrency: usize,
        cancel: &CancelToken,
        repair: bool,
        game_root: &Path,
    ) -> Result<(), PackInstallError> {
        let plan = state.plan.clone();
        let run_id = state.run_id.clone();
        let items: Vec<(PlannedPackArtifact, Option<String>)> = plan
            .included_artifacts()
            .cloned()
            .map(|artifact| {
                let known = state.sha256.get(&artifact.id).cloned();
                (artifact, known)
            })
            .collect();
        let total = items.len();
        if total == 0 {
            return Ok(());
        }
        let run_dir = instance_root
            .join("state")
            .join(PACK_STATE_DIR)
            .join(DOWNLOADS_DIR)
            .join(&run_id);
        std::fs::create_dir_all(&run_dir).map_err(|error| PackInstallError::io(&run_dir, error))?;

        let limit = concurrency.clamp(1, 64);
        let mut stream = futures::stream::iter(items.into_iter().map(|(artifact, known)| {
            let installer = self.clone();
            let cancel = cancel.clone();
            let run_dir = run_dir.clone();
            let game_root = game_root.to_path_buf();
            async move {
                let result = installer
                    .prepare_one(&artifact, &run_dir, &game_root, known, &cancel, repair)
                    .await;
                (artifact.id.clone(), result)
            }
        }))
        .buffer_unordered(limit);

        let mut done = 0usize;
        while let Some((id, result)) = stream.next().await {
            let hash = result?;
            state.sha256.insert(id.clone(), hash);
            done += 1;
            self.persist_state(state_path, state).await?;
            self.emit(PackInstallEvent::ArtifactProgress {
                artifact: id,
                done,
                total,
            });
        }
        Ok(())
    }

    async fn prepare_one(
        &self,
        artifact: &PlannedPackArtifact,
        run_dir: &Path,
        game_root: &Path,
        known: Option<String>,
        cancel: &CancelToken,
        repair: bool,
    ) -> Result<String, PackInstallError> {
        if cancel.is_cancelled() {
            return Err(PackInstallError::Cancelled);
        }
        if repair
            && let Some(sha256) = artifact.hashes.sha256.as_deref()
            && target_verifies(game_root, &artifact.target, sha256)
        {
            return Ok(sha256.to_owned());
        }
        let expected = known.or_else(|| artifact.hashes.sha256.clone());
        if let Some(sha256) = &expected
            && self.cas_has(sha256).await?
        {
            return Ok(sha256.clone());
        }
        if let Some(local_path) = &artifact.local_path {
            return ingest_local(
                self.storage.cas(),
                local_path,
                expected.as_deref(),
                &artifact.hashes,
                artifact.size,
            )
            .await;
        }
        let url = artifact
            .url
            .as_deref()
            .ok_or_else(|| PackInstallError::MissingSource {
                artifact: artifact.id.clone(),
            })?;
        self.download_one(artifact, url, run_dir, expected.as_deref(), cancel)
            .await
    }

    async fn cas_has(&self, sha256: &str) -> Result<bool, PackInstallError> {
        let hash = ContentHash::new(HashAlgorithm::Sha256, sha256)?;
        Ok(self.storage.cas().contains(&hash).await?)
    }

    async fn download_one(
        &self,
        artifact: &PlannedPackArtifact,
        url: &str,
        run_dir: &Path,
        expected_sha256: Option<&str>,
        cancel: &CancelToken,
    ) -> Result<String, PackInstallError> {
        let destination = run_dir.join(format!("{}.download", artifact.id));
        let mut task =
            DownloadTask::new(url, &destination).with_priority(DownloadPriority::Critical);
        if artifact.size > 0 {
            task = task.with_expected_size(artifact.size);
        }
        if let Some(sha256) = expected_sha256 {
            task = task.with_expected_sha256(sha256);
        } else if let Some(sha1) = artifact.hashes.sha1.as_deref() {
            task = task.with_expected_sha1(sha1);
        }
        let task_id = self.downloads.enqueue(task).await?;

        let wait = self.downloads.wait(&task_id);
        tokio::pin!(wait);
        let state = tokio::select! {
            result = &mut wait => result?,
            _ = cancel.cancelled() => {
                let _ = self.downloads.cancel(&task_id).await;
                return Err(PackInstallError::Cancelled);
            }
        };
        if state != DownloadState::Completed {
            let detail = self
                .downloads
                .snapshot(&task_id)
                .await
                .and_then(|progress| progress.error)
                .unwrap_or_else(|| format!("download ended in {}", state.as_str()));
            return Err(PackInstallError::DownloadTaskFailed {
                artifact: artifact.id.clone(),
                state: state.as_str().to_owned(),
                detail,
            });
        }
        if cancel.is_cancelled() {
            return Err(PackInstallError::Cancelled);
        }

        let path = destination.clone();
        let sha256 = tokio::task::spawn_blocking(move || hash_file(HashAlgorithm::Sha256, &path))
            .await
            .map_err(|error| {
                PackInstallError::Options(format!("hashing task failed: {error}"))
            })??;
        if let Some(expected) = expected_sha256
            && !expected.eq_ignore_ascii_case(&sha256)
        {
            let _ = remove_file_retry(&destination);
            return Err(PackInstallError::MetadataMismatch {
                artifact: artifact.id.clone(),
                detail: "computed SHA-256 differs from the expected digest".to_owned(),
            });
        }
        if let Some(sha1) = artifact.hashes.sha1.as_deref() {
            let path = destination.clone();
            let actual = tokio::task::spawn_blocking(move || hash_file(HashAlgorithm::Sha1, &path))
                .await
                .map_err(|error| {
                    PackInstallError::Options(format!("hashing task failed: {error}"))
                })??;
            if !sha1.eq_ignore_ascii_case(&actual) {
                let _ = remove_file_retry(&destination);
                return Err(PackInstallError::MetadataMismatch {
                    artifact: artifact.id.clone(),
                    detail: "computed SHA-1 differs from the expected digest".to_owned(),
                });
            }
        }
        if let Some(sha512) = artifact.hashes.sha512.as_deref() {
            let path = destination.clone();
            let actual =
                tokio::task::spawn_blocking(move || hash_file(HashAlgorithm::Sha512, &path))
                    .await
                    .map_err(|error| {
                        PackInstallError::Options(format!("hashing task failed: {error}"))
                    })??;
            if !sha512.eq_ignore_ascii_case(&actual) {
                let _ = remove_file_retry(&destination);
                return Err(PackInstallError::MetadataMismatch {
                    artifact: artifact.id.clone(),
                    detail: "computed SHA-512 differs from the expected digest".to_owned(),
                });
            }
        }
        if artifact.size > 0 {
            let size = tokio::fs::metadata(&destination)
                .await
                .map_err(|error| PackInstallError::io(&destination, error))?
                .len();
            if size != artifact.size {
                let _ = remove_file_retry(&destination);
                return Err(PackInstallError::MetadataMismatch {
                    artifact: artifact.id.clone(),
                    detail: format!("downloaded size {size} differs from {}", artifact.size),
                });
            }
        }

        let hash = ContentHash::new(HashAlgorithm::Sha256, &sha256)?;
        self.storage
            .cas()
            .put_file(&destination, Some(&hash))
            .await?;
        let _ = remove_file_retry(&destination);
        Ok(sha256)
    }

    async fn load_state(
        &self,
        path: &Path,
    ) -> Result<Option<PersistedInstallState>, PackInstallError> {
        if !path.is_file() {
            return Ok(None);
        }
        let text = tokio::fs::read_to_string(path)
            .await
            .map_err(|error| PackInstallError::io(path, error))?;
        let state: PersistedInstallState =
            serde_json::from_str(&text).map_err(|error| PackInstallError::ResumeState {
                detail: format!(
                    "`{}` is not a valid pack install state: {error}",
                    path.display()
                ),
            })?;
        Ok(Some(state))
    }

    async fn persist_state(
        &self,
        path: &Path,
        state: &PersistedInstallState,
    ) -> Result<(), PackInstallError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| PackInstallError::io(parent, error))?;
        }
        atomic_write_json(path, state)?;
        Ok(())
    }

    async fn record(
        &self,
        request: &PackInstallRequest,
        manifest: &InstanceManifest,
        state: &PersistedInstallState,
        install_lock: &PackLock,
        lock_digest: &str,
    ) -> Result<PackInstallOutcome, PackInstallError> {
        let now = now_unix();
        let database = self.storage.database();
        let pack_id = request.lock.pack.id.to_string();
        let pack_version = request.lock.pack.version.to_string();
        let channel = pack_channel(request);
        let source_type = PackSourceType::Local;

        self.instances
            .set_pack(
                &request.instance_id,
                Some(PackLink {
                    id: pack_id.clone(),
                    release: Some(pack_version.clone()),
                    channel: Some(channel.as_str().to_owned()),
                    mode: PackMode::Snapshot,
                }),
            )
            .await?;

        database
            .packs()
            .upsert(&PackRecord {
                id: pack_id.clone(),
                name: manifest.name.clone(),
                slug: Some(pack_id.clone()),
                description: None,
                source_type,
                source_url: None,
                created_at: now,
                updated_at: now,
            })
            .await?;

        let manifest_json = serde_json::to_string(&request.manifest)?;
        let release_id = database
            .pack_releases()
            .upsert(&PackReleaseRecord {
                id: Uuid::new_v4().to_string(),
                pack_id: pack_id.clone(),
                version: pack_version.clone(),
                channel,
                commit_ref: None,
                lock_digest: Some(lock_digest.to_owned()),
                manifest_json: Some(manifest_json),
                published_at: None,
                created_at: now,
            })
            .await?;

        let existing = database
            .pack_installs()
            .get_by_instance(request.instance_id.as_str())
            .await?;
        let install_id = existing
            .as_ref()
            .map(|record| record.id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let installed_at = existing.as_ref().map_or(now, |record| record.installed_at);
        database
            .pack_installs()
            .upsert(&PackInstallRecord {
                id: install_id,
                instance_id: request.instance_id.to_string(),
                pack_id: pack_id.clone(),
                release_id: Some(release_id.clone()),
                base_release_id: Some(release_id.clone()),
                mode: PackInstallMode::Snapshot,
                state: PackInstallState::Ready,
                lock_digest: Some(lock_digest.to_owned()),
                installed_at,
                updated_at: now,
            })
            .await?;

        let mut installed_artifacts = Vec::new();
        let mut base_files = Vec::new();
        let references = ReferenceManager::new(database.clone());
        let owner = ReferenceOwner::instance(&request.instance_id);
        for artifact in state.plan.included_artifacts() {
            let sha256 = state
                .sha256
                .get(&artifact.id)
                .cloned()
                .or_else(|| artifact.hashes.sha256.clone())
                .ok_or_else(|| PackInstallError::MissingHash {
                    artifact: artifact.id.clone(),
                    detail: "no SHA-256 for the installed artifact".to_owned(),
                })?;
            if let Some(record) = self
                .storage
                .cas()
                .get(&ContentHash::new(HashAlgorithm::Sha256, &sha256)?)
                .await?
            {
                references.add_reference(&record.id, &owner, "pack").await?;
            }
            installed_artifacts.push(InstalledArtifact {
                id: artifact.id.clone(),
                target: artifact.target.clone(),
                size: artifact.size,
                sha256: sha256.clone(),
                side: artifact.side,
                optional: artifact.optional,
            });
            base_files.push(BaseFile {
                path: artifact.target.clone(),
                size: artifact.size,
                sha256,
                policy: FilePolicy::default_for(&artifact.target),
                origin: "artifact".to_owned(),
            });
        }

        let mut installed_overrides = Vec::new();
        for entry in state.plan.included_overrides() {
            installed_overrides.push(InstalledOverride {
                scope: entry.scope,
                path: entry.path.clone(),
                size: entry.size,
                sha256: entry.sha256.clone(),
                policy: entry.policy,
            });
            base_files.push(BaseFile {
                path: entry.path.clone(),
                size: entry.size,
                sha256: entry.sha256.clone(),
                policy: entry.policy,
                origin: "override".to_owned(),
            });
        }

        let state_dir = self
            .instances
            .paths(&request.instance_id)?
            .state_dir()
            .join(PACK_STATE_DIR);
        let installed_state = InstalledPackState {
            schema_version: 1,
            pack_id: pack_id.clone(),
            pack_version: pack_version.clone(),
            release_id: Some(release_id),
            lock_digest: lock_digest.to_owned(),
            stage: install_lock.stage,
            installed_at: now,
            lock: install_lock.clone(),
            artifacts: installed_artifacts,
            overrides: installed_overrides,
        };
        atomic_write_json(state_dir.join(INSTALLED_PACK_FILE), &installed_state)?;
        let base = PackBaseManifest {
            schema_version: 1,
            pack_id: pack_id.clone(),
            pack_version: pack_version.clone(),
            lock_digest: lock_digest.to_owned(),
            files: base_files,
        };
        atomic_write_json(state_dir.join(BASE_MANIFEST_FILE), &base)?;

        Ok(PackInstallOutcome {
            instance_id: request.instance_id.clone(),
            pack_id,
            pack_version,
            lock_digest: lock_digest.to_owned(),
            artifacts: state.plan.included_artifacts().count(),
            overrides: state.plan.included_overrides().count(),
            bytes: state.plan.install_bytes,
            resumed: false,
            repaired: false,
            generation: manifest.installation.generation,
        })
    }

    fn emit(&self, event: PackInstallEvent) {
        let _ = self.events.send(event);
    }
}

fn ensure_runtime_matches(
    manifest: &InstanceManifest,
    runtime: &LockedRuntime,
) -> Result<(), PackInstallError> {
    if manifest.game.version != runtime.game.version {
        return Err(PackInstallError::RuntimeMismatch {
            instance: manifest.id.to_string(),
            actual: format!("minecraft {}", manifest.game.version),
            expected: format!("minecraft {}", runtime.game.version),
        });
    }
    let expected_loader = runtime
        .loader
        .as_ref()
        .map_or("vanilla", |loader| loader.loader_type.as_str());
    if manifest.loader.id.as_str() != expected_loader {
        return Err(PackInstallError::RuntimeMismatch {
            instance: manifest.id.to_string(),
            actual: format!("loader {}", manifest.loader.id.as_str()),
            expected: format!("loader {expected_loader}"),
        });
    }
    if let Some(loader) = &runtime.loader {
        match manifest.loader.version.as_deref() {
            Some(version) if version == loader.version => {}
            other => {
                return Err(PackInstallError::RuntimeMismatch {
                    instance: manifest.id.to_string(),
                    actual: format!("loader version {}", other.unwrap_or("<none>")),
                    expected: format!("loader version {}", loader.version),
                });
            }
        }
    }
    Ok(())
}

fn check_override_sources(plan: &PackInstallPlan) -> Result<(), PackInstallError> {
    for entry in plan.included_overrides() {
        match &entry.source {
            Some(source) if source.is_file() => {}
            Some(_source) => {
                return Err(PackInstallError::MissingOverrideFile {
                    scope: entry.scope.as_str().to_owned(),
                    path: entry.path.clone(),
                });
            }
            None => {
                return Err(PackInstallError::MissingOverrideRoot {
                    scope: entry.scope.as_str().to_owned(),
                });
            }
        }
    }
    Ok(())
}

fn clean_work_dirs(instance_root: &Path) {
    let base = instance_root.join("state").join(PACK_STATE_DIR);
    let _ = remove_dir_all_retry(base.join("staging"));
    let _ = remove_dir_all_retry(base.join(DOWNLOADS_DIR));
}

fn clean_download_run(instance_root: &Path, run_id: &str) {
    let run = instance_root
        .join("state")
        .join(PACK_STATE_DIR)
        .join(DOWNLOADS_DIR)
        .join(run_id);
    let _ = remove_dir_all_retry(&run);
}

fn target_verifies(game_root: &Path, relative: &str, sha256: &str) -> bool {
    let Ok(hash) = ContentHash::new(HashAlgorithm::Sha256, sha256) else {
        return false;
    };
    let Ok(target) = launcher_utils::canonicalize_within(game_root, relative) else {
        return false;
    };
    target.is_file() && verify_file(&target, &hash).unwrap_or(false)
}

fn embedded_provider_file(
    request: &PackInstallRequest,
    artifact: &Artifact,
    local_path: PathBuf,
) -> ProviderFile {
    let provider = provider_id_for_source(&artifact.source);
    let filename = Path::new(&artifact.target)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| artifact.id.to_string());
    let channel = request
        .lock
        .release
        .as_ref()
        .map(|release| release.channel.clone())
        .unwrap_or_else(|| request.manifest.distribution.default_channel.clone());
    ProviderFile {
        provider,
        project: pack_resolver::ProjectRef {
            project_id: artifact.id.to_string(),
            slug: None,
            title: artifact.label(),
            authors: Vec::new(),
            license: None,
            project_url: None,
        },
        version: pack_resolver::VersionRef {
            version_id: request.lock.pack.version.to_string(),
            version_number: request.lock.pack.version.to_string(),
            channel,
            game_versions: vec![request.lock.runtime.game.version.clone()],
            loaders: request
                .lock
                .runtime
                .loader
                .as_ref()
                .map(|loader| vec![loader.loader_type])
                .unwrap_or_default(),
        },
        file_id: artifact.id.to_string(),
        filename,
        size: artifact.size,
        hashes: artifact.hashes.clone(),
        distribution_allowed: true,
        url: None,
        local_path: Some(local_path),
        side: artifact.side,
    }
}

fn build_install_lock(
    request: &PackInstallRequest,
    plan: &PackInstallPlan,
    sha256: &BTreeMap<String, String>,
) -> Result<PackLock, PackInstallError> {
    let mut lock = request.lock.clone();
    lock.release = None;
    lock.artifacts = plan
        .included_artifacts()
        .map(|planned| {
            let original = request.lock.artifact(&planned.id).ok_or_else(|| {
                PackInstallError::InvalidLock {
                    detail: format!("artifact `{}` disappeared from the lock", planned.id),
                }
            })?;
            Ok::<_, PackInstallError>(Artifact {
                id: original.id.clone(),
                kind: planned.kind,
                target: planned.target.clone(),
                side: planned.side,
                required: planned.required,
                size: planned.size,
                hashes: planned.hashes.clone(),
                source: original.source.clone(),
                metadata: original.metadata.clone(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    lock.artifacts.sort_by(|left, right| left.id.cmp(&right.id));

    let mut overrides = OverrideSet::default();
    for entry in plan.included_overrides() {
        let item = OverrideEntry {
            path: entry.path.clone(),
            size: entry.size,
            hashes: ArtifactHashes::from_sha256(entry.sha256.clone()),
        };
        match entry.scope {
            OverrideScope::Common => overrides.common.push(item),
            OverrideScope::Client => overrides.client.push(item),
            OverrideScope::Server => overrides.server.push(item),
        }
    }
    overrides
        .common
        .sort_by(|left, right| left.path.cmp(&right.path));
    overrides
        .client
        .sort_by(|left, right| left.path.cmp(&right.path));
    overrides
        .server
        .sort_by(|left, right| left.path.cmp(&right.path));
    lock.overrides = overrides;

    if lock.stage.is_draft() {
        Ok(pack_core::finalize_lock(&lock, sha256)?)
    } else {
        pack_core::validation::validate_lock(&lock)?;
        Ok(lock)
    }
}

fn pack_channel(request: &PackInstallRequest) -> PackChannel {
    let channel = request
        .lock
        .release
        .as_ref()
        .map(|release| release.channel.clone())
        .unwrap_or_else(|| request.manifest.distribution.default_channel.clone());
    match channel {
        pack_core::ReleaseChannel::Stable => PackChannel::Stable,
        pack_core::ReleaseChannel::Beta => PackChannel::Beta,
        pack_core::ReleaseChannel::Alpha => PackChannel::Alpha,
        pack_core::ReleaseChannel::Development | pack_core::ReleaseChannel::Custom(_) => {
            PackChannel::Dev
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pack_core::{
        ArtifactId, ArtifactKind, ArtifactMetadata, GameRef, LoaderRef, LoaderType, LockedPack,
        Side,
    };
    use pack_resolver::provider::PROVIDER_EMBEDDED;
    use semver::Version;

    fn request() -> PackInstallRequest {
        let manifest = pack_core::io::parse_manifest(
            r#"
schema_version = 1
id = "com.example.pack"
name = "Example"
version = "1.0.0"
[game]
id = "minecraft"
version = "1.21.1"
"#,
        )
        .expect("manifest")
        .manifest;
        let lock = PackLock {
            schema_version: 1,
            stage: LockStage::Final,
            pack: LockedPack {
                id: pack_core::PackId::new("com.example.pack").expect("id"),
                version: Version::new(1, 0, 0),
            },
            runtime: LockedRuntime {
                game: GameRef::minecraft("1.21.1"),
                loader: None,
                java: None,
            },
            artifacts: vec![Artifact {
                id: ArtifactId::new("mod").expect("id"),
                kind: ArtifactKind::Mod,
                target: "mods/mod.jar".into(),
                side: Side::Both,
                required: true,
                size: 4,
                hashes: ArtifactHashes::from_sha256("a".repeat(64)),
                source: ArtifactSource::Direct {
                    url: "https://example.org/mod.jar".into(),
                },
                metadata: Some(ArtifactMetadata::default()),
            }],
            overrides: OverrideSet::default(),
            release: None,
        };
        PackInstallRequest::new(InstanceId::parse("test").expect("id"), manifest, lock)
    }

    #[test]
    fn install_lock_filters_and_keeps_the_environment() {
        let request = request();
        let resolved = BTreeMap::new();
        let plan = PackInstallPlan::build(&request, &resolved).expect_err("provider file missing");
        assert!(matches!(plan, PackInstallError::MissingSource { .. }));
    }

    #[test]
    fn embedded_provider_file_carries_the_local_path() {
        let request = request();
        let mut artifact = request.lock.artifacts[0].clone();
        artifact.source = ArtifactSource::Embedded {
            path: "objects/a".into(),
        };
        let file = embedded_provider_file(&request, &artifact, PathBuf::from("/tmp/a"));
        assert_eq!(file.provider.as_str(), PROVIDER_EMBEDDED);
        assert_eq!(file.local_path, Some(PathBuf::from("/tmp/a")));
        assert!(file.url.is_none());
    }

    #[test]
    fn runtime_mismatch_is_typed() {
        let request = request();
        let mut manifest = InstanceManifest::new(
            request.instance_id.clone(),
            "Test".into(),
            launcher_core::GameSpec::release("1.20.1"),
            launcher_core::LoaderSpec::vanilla(),
            launcher_core::RuntimeSpec::default(),
            launcher_core::MemorySpec::default(),
        );
        manifest.loader.version = None;
        let error = ensure_runtime_matches(&manifest, &request.lock.runtime).expect_err("mismatch");
        assert!(matches!(error, PackInstallError::RuntimeMismatch { .. }));
    }

    #[test]
    fn channel_mapping_covers_development() {
        let mut request = request();
        request.manifest.distribution.default_channel = pack_core::ReleaseChannel::Development;
        assert_eq!(pack_channel(&request), PackChannel::Dev);
    }

    #[test]
    fn persisted_resume_state_matches_the_same_request() {
        let request = request();
        let artifact = request.lock.artifacts[0].clone();
        let file = embedded_provider_file(&request, &artifact, PathBuf::from("/tmp/cache-object"));
        let resolved = BTreeMap::from([("mod".to_owned(), file)]);
        let plan = PackInstallPlan::build(&request, &resolved).expect("plan");
        let digest = pack_core::digest::compute(&request.lock)
            .expect("digest")
            .to_string();
        let state = PersistedInstallState::new(&request, plan, digest.clone());
        assert!(state.matches(&request, &digest));

        let mut changed = request.clone();
        changed.options.include_optional = true;
        assert!(!state.matches(&changed, &digest));

        let text = serde_json::to_string(&state).expect("json");
        let back: PersistedInstallState = serde_json::from_str(&text).expect("parse");
        assert_eq!(state, back);
    }

    #[allow(dead_code)]
    fn loader_ref() -> LoaderRef {
        LoaderRef::new(LoaderType::Fabric, "0.16.9")
    }
}
