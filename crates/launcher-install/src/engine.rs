//! Installation orchestration: resolve, plan, download, verify, commit, recover.
//!
//! The engine never branches on a loader name. It asks the registry for an
//! adapter, lets the adapter compile the plan, then executes that plan with the
//! shared download, storage and transaction layers.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;

use launcher_cache::{CacheConfig, CacheNamespace, CachePreset, LauncherCache, TempDirGuard};
use launcher_core::{
    DomainEvent, EventContext, EventSink, InstallationId, InstanceId, InstanceManager,
    InstanceState, LoaderId, StateTransitionError,
};
use launcher_db::{
    Database, InstallationRecord, InstallationState, InstallationStepKind, InstallationStepRecord,
    InstallationStepState,
};
use launcher_download::{DownloadManager, DownloadPriority, DownloadState, DownloadTask};
use launcher_metadata::{AssetIndex, InstallerArchive, MetadataSource, ProcessorSide, VersionId};
use launcher_resolver::{
    DependencyResolver, MergedVersion, ResolveContext, ResolveRequest, ResolverError,
    resolve_version,
};
use launcher_storage::assets as storage_assets;
use launcher_storage::{
    LinkPolicy, LocalStorage, NativeJarSpec, NativeLimits, NativeWorkspace, ReferenceManager,
    ReferenceOwner, StepState, StorageCategory, StorageManager, TransactionManager,
    TransactionSpec, VersionLocation, read_active_generation, versions,
};
use launcher_utils::{
    ContentHash, HashAlgorithm, OperationId, Progress, Timestamp, atomic_write, hash_file,
    hash_reader, now_unix, safe_join, verify_file,
};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::adapter::{LoaderRegistry, PlanContext, ResolvedLoader};
use crate::assets::{PlanAssetLayout, PlannedAssetRef, PlannedAssets};
use crate::error::{InstallError, InstallErrorCategory};
use crate::events::{CancelToken, InstallEvent};
use crate::plan::{
    ArtifactRole, InstallPlan, InstallStep, InstalledState, PlanCategory, PlannedArtifact,
    PlannedHash, PlannedRuntime, ProfileKind, ProfileRef, RuntimeLogging, RuntimeProfile,
    processor_index,
};
use crate::processor::{ProcessorEngine, ProcessorPolicy, ProcessorReportOutput};
use crate::request::{InstallRequest, InstallSide};

/// Free space kept on every target volume unless the request overrides it.
pub const DEFAULT_RESERVE_BYTES: u64 = 64 * 1024 * 1024;

/// Largest Maven sidecar body we accept (a hex digest plus a newline is tiny).
const MAX_SIDECAR_BYTES: u64 = 4096;

/// What a successful installation produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    /// Installation attempt.
    pub installation_id: String,
    /// Instance that is now ready.
    pub instance_id: InstanceId,
    /// Live generation.
    pub generation: u64,
    /// Number of artifact files.
    pub artifacts: usize,
    /// Artifact bytes.
    pub bytes: u64,
    /// True when this call resumed an older attempt.
    pub resumed: bool,
}

/// What crash recovery decided for one attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecoveryActionKind {
    /// The generation was already live; the DB and manifest were reconciled.
    AlreadyCommitted,
    /// Work is incomplete and can be resumed without re-downloading valid files.
    NeedsResume,
}

impl RecoveryActionKind {
    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyCommitted => "already_committed",
            Self::NeedsResume => "needs_resume",
        }
    }
}

/// One recovery classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationRecovery {
    /// Installation attempt.
    pub installation_id: String,
    /// Instance it belongs to.
    pub instance_id: InstanceId,
    /// What recovery decided.
    pub action: RecoveryActionKind,
    /// Live generation, when one exists.
    pub generation: Option<u64>,
    /// True when partial staging was rolled back.
    pub rolled_back: bool,
    /// Human detail.
    pub message: String,
}

/// Production installation engine.
pub struct InstallEngine {
    storage: LocalStorage,
    downloads: DownloadManager,
    metadata: Arc<dyn MetadataSource>,
    instances: InstanceManager,
    adapters: LoaderRegistry,
    events: broadcast::Sender<InstallEvent>,
    sink: Option<Arc<dyn EventSink>>,
    resolver: DependencyResolver,
    processors: ProcessorEngine,
    resources_base: String,
    cache: Option<LauncherCache>,
}

impl InstallEngine {
    /// Build an engine from its shared components.
    pub fn new(
        storage: LocalStorage,
        downloads: DownloadManager,
        metadata: Arc<dyn MetadataSource>,
        instances: InstanceManager,
        adapters: LoaderRegistry,
    ) -> Self {
        let (events, _) = broadcast::channel(512);
        let cache = match LauncherCache::open(CacheConfig::for_data_root(storage.data_root())) {
            Ok(cache) => Some(cache),
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    data_root = %storage.data_root().display(),
                    "install cache could not be opened; staging uses the legacy paths"
                );
                None
            }
        };
        Self {
            storage,
            downloads,
            metadata,
            instances,
            adapters,
            events,
            sink: None,
            resolver: DependencyResolver::new(),
            processors: ProcessorEngine::new(),
            resources_base: launcher_resolver::assets::RESOURCES_BASE.to_owned(),
            cache,
        }
    }

    /// Replace the cache used for installer extraction and processor scratch.
    #[must_use]
    pub fn with_cache(mut self, cache: LauncherCache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Run processor steps through a specific [`ProcessorEngine`].
    ///
    /// Tests inject a scripted [`crate::processor::ProcessRunner`]; production keeps
    /// the default OS process runner. The engine is still the real one.
    #[must_use]
    pub fn with_processor_engine(mut self, processors: ProcessorEngine) -> Self {
        self.processors = processors;
        self
    }

    /// Override the host that serves asset objects (mirror or local fixture).
    #[must_use]
    pub fn with_resources_base(mut self, base: impl Into<String>) -> Self {
        self.resources_base = base.into().trim().trim_end_matches('/').to_owned();
        self
    }

    /// Publish matching [`DomainEvent`]s to the shared event bus.
    #[must_use]
    pub fn with_events(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Subscribe to installation-specific events.
    pub fn subscribe(&self) -> broadcast::Receiver<InstallEvent> {
        self.events.subscribe()
    }

    /// Registered loader adapters.
    pub fn adapters(&self) -> &LoaderRegistry {
        &self.adapters
    }

    fn db(&self) -> &Database {
        self.instances.database()
    }

    /// Resolve metadata and compile a plan without touching the instance.
    pub async fn plan(&self, request: &InstallRequest) -> Result<InstallPlan, InstallError> {
        request.validate()?;
        self.compile_plan(request).await
    }

    /// Install or resume with a fresh cancellation token.
    pub async fn install(&self, request: InstallRequest) -> Result<InstallOutcome, InstallError> {
        self.install_cancellable(request, CancelToken::new()).await
    }

    /// Install or resume while honouring an external cancellation token.
    pub async fn install_cancellable(
        &self,
        request: InstallRequest,
        token: CancelToken,
    ) -> Result<InstallOutcome, InstallError> {
        request.validate()?;
        let manifest = self.instances.get(&request.instance_id).await?;
        if manifest.game.version != request.game.version {
            return Err(InstallError::request(format!(
                "instance `{}` targets game `{}` but the request names `{}`",
                request.instance_id, manifest.game.version, request.game.version
            )));
        }
        if manifest.loader.id.as_str() != request.loader_id() {
            return Err(InstallError::request(format!(
                "instance `{}` uses loader `{}` but the request names `{}`",
                request.instance_id,
                manifest.loader.id.as_str(),
                request.loader_id()
            )));
        }

        for record in self
            .db()
            .installations()
            .list_by_instance(request.instance_id.as_str())
            .await?
            .into_iter()
            .rev()
        {
            if !matches!(
                record.state,
                InstallationState::Running
                    | InstallationState::Paused
                    | InstallationState::Cancelled
                    | InstallationState::Failed
            ) {
                continue;
            }
            let Some(json) = record.plan_json.as_deref() else {
                continue;
            };
            let Ok(plan) = InstallPlan::from_json(json) else {
                continue;
            };
            if plan_matches(&plan, &request) {
                tracing::info!(installation = %record.id, "resuming an unfinished installation");
                return self.resume_cancellable(&record.id, token).await;
            }
        }

        let plan = self.compile_plan(&request).await?;
        if plan.needs_processors() && !plan.execution.processors.enabled {
            let processors = plan
                .steps
                .iter()
                .filter(|step| matches!(step, InstallStep::RunProcessor { .. }))
                .count();
            return Err(InstallError::ProcessorConsentRequired {
                loader: request.loader_id().to_owned(),
                processors,
            });
        }
        let installation_id = self.persist_plan(&plan, request.loader_id()).await?;
        let core = self.core_installation(&installation_id)?;
        let context = EventContext::new(OperationId::new())
            .with_instance(plan.instance_id.clone())
            .with_installation(core);
        let loader = LoaderId::parse(request.loader_id())
            .map_err(|error| InstallError::request(format!("invalid loader id: {error}")))?;

        self.emit(InstallEvent::Started {
            installation_id: installation_id.clone(),
            instance_id: plan.instance_id.clone(),
            game_version: plan.game.version.clone(),
            loader: plan.loader.as_ref().map(|loader| loader.version.clone()),
        });
        self.publish(DomainEvent::InstallationStarted {
            context: context.clone(),
            game_version: plan.game.version.clone(),
            loader: loader.clone(),
        });
        self.publish(DomainEvent::MetadataResolved {
            context: context.clone(),
            game_version: plan.game.version.clone(),
            loader_version: plan.loader.as_ref().map(|loader| loader.version.clone()),
        });
        self.emit(InstallEvent::PlanReady {
            installation_id: installation_id.clone(),
            generation: plan.generation,
            artifacts: plan.artifacts.len(),
            estimated_disk_bytes: plan.estimated_disk_bytes,
        });

        if let Err(error) = self.preflight(&plan).await {
            self.finish_failed(&installation_id, &plan, &error).await;
            return Err(error);
        }

        self.execute(&installation_id, &plan, &token, false).await
    }

    /// Resume one persisted attempt with a fresh token.
    pub async fn resume(&self, installation_id: &str) -> Result<InstallOutcome, InstallError> {
        self.resume_cancellable(installation_id, CancelToken::new())
            .await
    }

    /// Resume one persisted attempt with an external token.
    pub async fn resume_cancellable(
        &self,
        installation_id: &str,
        token: CancelToken,
    ) -> Result<InstallOutcome, InstallError> {
        let record = self
            .db()
            .installations()
            .get(installation_id)
            .await?
            .ok_or_else(|| {
                InstallError::request(format!("installation `{installation_id}` not found"))
            })?;
        let json = record.plan_json.as_deref().ok_or_else(|| {
            InstallError::request(format!(
                "installation `{installation_id}` has no stored plan"
            ))
        })?;
        let plan = InstallPlan::from_json(json)?;
        self.recover_transactions(&plan.instance_id).await?;

        let paths = self.instances.paths(&plan.instance_id)?;
        if let Some(pointer) = read_active_generation(paths.root())?
            && pointer.generation >= plan.generation
        {
            self.finish_committed(installation_id, &plan, pointer.generation)
                .await?;
            return Ok(outcome_for(
                &plan,
                installation_id,
                pointer.generation,
                true,
            ));
        }
        if record.state == InstallationState::Committed {
            self.finish_committed(installation_id, &plan, plan.generation)
                .await?;
            return Ok(outcome_for(&plan, installation_id, plan.generation, true));
        }

        let total = plan.steps.len();
        let completed = self
            .db()
            .installation_steps()
            .list_for_installation(installation_id)
            .await?
            .iter()
            .filter(|step| {
                matches!(
                    step.state,
                    InstallationStepState::Completed | InstallationStepState::Skipped
                )
            })
            .count();
        self.emit(InstallEvent::Resumed {
            installation_id: installation_id.to_owned(),
            generation: plan.generation,
            completed_steps: completed,
            total_steps: total,
        });
        self.execute(installation_id, &plan, &token, true).await
    }

    /// Classify every active attempt without downloading anything.
    pub async fn recover(&self) -> Result<Vec<InstallationRecovery>, InstallError> {
        let active = self.db().installations().list_active().await?;
        let mut out = Vec::with_capacity(active.len());
        for record in active {
            out.push(self.recover_installation(&record.id).await?);
        }
        Ok(out)
    }

    /// Classify one attempt and reconcile the live generation/manifest.
    pub async fn recover_installation(
        &self,
        installation_id: &str,
    ) -> Result<InstallationRecovery, InstallError> {
        let record = self
            .db()
            .installations()
            .get(installation_id)
            .await?
            .ok_or_else(|| {
                InstallError::request(format!("installation `{installation_id}` not found"))
            })?;
        let Some(json) = record.plan_json.as_deref() else {
            return Err(InstallError::request(format!(
                "installation `{installation_id}` has no stored plan"
            )));
        };
        let plan = InstallPlan::from_json(json)?;
        let report = self.recover_transactions(&plan.instance_id).await?;
        let rolled_back = report
            .iter()
            .any(|entry| entry.action == launcher_storage::RecoveryAction::RolledBack);

        let paths = self.instances.paths(&plan.instance_id)?;
        if let Some(pointer) = read_active_generation(paths.root())?
            && pointer.generation >= plan.generation
        {
            self.finish_committed(installation_id, &plan, pointer.generation)
                .await?;
            self.emit(InstallEvent::Recovered {
                installation_id: installation_id.to_owned(),
                action: RecoveryActionKind::AlreadyCommitted.as_str().to_owned(),
                generation: Some(pointer.generation),
            });
            return Ok(InstallationRecovery {
                installation_id: installation_id.to_owned(),
                instance_id: plan.instance_id.clone(),
                action: RecoveryActionKind::AlreadyCommitted,
                generation: Some(pointer.generation),
                rolled_back,
                message: "generation was already live; installation and manifest reconciled"
                    .to_owned(),
            });
        }

        for step in self
            .db()
            .installation_steps()
            .list_for_installation(installation_id)
            .await?
        {
            if !matches!(
                step.state,
                InstallationStepState::Completed | InstallationStepState::Skipped
            ) {
                self.db()
                    .installation_steps()
                    .set_state(&step.id, InstallationStepState::Pending, now_unix(), None)
                    .await?;
            }
        }
        self.db()
            .installations()
            .set_state(installation_id, InstallationState::Paused, now_unix(), None)
            .await?;
        let _ = self
            .drive_instance(&plan.instance_id, InstanceState::Incomplete)
            .await;
        self.emit(InstallEvent::Recovered {
            installation_id: installation_id.to_owned(),
            action: RecoveryActionKind::NeedsResume.as_str().to_owned(),
            generation: None,
        });

        Ok(InstallationRecovery {
            installation_id: installation_id.to_owned(),
            instance_id: plan.instance_id.clone(),
            action: RecoveryActionKind::NeedsResume,
            generation: None,
            rolled_back,
            message: if rolled_back {
                "partial staging was rolled back; call resume to continue".to_owned()
            } else {
                "attempt is incomplete; call resume to continue".to_owned()
            },
        })
    }

    async fn compile_plan(&self, request: &InstallRequest) -> Result<InstallPlan, InstallError> {
        let version_id = VersionId::new(request.game.version.clone())
            .map_err(|error| InstallError::request(format!("invalid game version: {error}")))?;
        let game = self.metadata.version(&version_id).await?;
        if game.id != version_id {
            return Err(InstallError::request(format!(
                "metadata returned `{}` for requested `{}`",
                game.id, version_id
            )));
        }
        let adapter = self.adapters.require(request.loader_id())?;
        let resolved = adapter.resolve(request, &game).await?;
        let merged = self.merge_version(&game, &resolved).await?;

        let asset_index: Option<AssetIndex> = if request.side == InstallSide::Client {
            match &merged.asset_index {
                Some(reference) => Some(self.metadata.asset_index(reference).await?),
                None => None,
            }
        } else {
            None
        };

        let resolve_context = ResolveContext::current();
        let mut resolve_request = ResolveRequest::new(&merged, resolve_context);
        if let Some(index) = &asset_index {
            resolve_request = resolve_request.with_asset_index(index);
        }
        if let Some(install_profile) = resolved.install_profile() {
            resolve_request = resolve_request.with_installer(install_profile);
        }
        let dependencies = self.resolver.resolve(&resolve_request)?;
        if dependencies.is_blocked() {
            return Err(InstallError::Resolver(Box::new(
                ResolverError::InvalidStructure {
                    message: format!(
                        "dependency resolution found blocking conflicts: {:?}",
                        dependencies.conflicts
                    ),
                },
            )));
        }
        if dependencies
            .libraries
            .iter()
            .chain(&dependencies.natives)
            .chain(&dependencies.installer_libraries)
            .any(|artifact| !artifact.is_verifiable())
        {
            return Err(InstallError::Resolver(Box::new(
                ResolverError::InvalidStructure {
                    message: "resolver emitted an artifact that cannot be verified".to_owned(),
                },
            )));
        }

        let java_major = match request.java.major_override() {
            Some(major) => major,
            None => u16::try_from(merged.java_major()).map_err(|_| {
                InstallError::request("resolved Java major does not fit in a runtime profile")
            })?,
        };
        if java_major == 0 {
            return Err(InstallError::request("resolved Java major is out of range"));
        }
        let runtime = PlannedRuntime {
            strategy: request.java.strategy(),
            java_major,
            custom_path: request
                .java
                .custom_path()
                .map(|path| path.to_string_lossy().into_owned()),
            component: merged
                .java_version
                .as_ref()
                .and_then(|java| java.component.clone()),
            platform: merged
                .java_version
                .as_ref()
                .and_then(|java| java.platform.clone()),
        };
        let profile = adapter.profile(request, &game, &merged, &resolved)?;
        let generation = self.next_generation(&request.instance_id).await?;

        let context = PlanContext {
            request,
            generation,
            game: &game,
            merged: &merged,
            dependencies: &dependencies,
            asset_index: asset_index.as_ref(),
            runtime: &runtime,
            profile: &profile,
            resolved: &resolved,
            resources_base: &self.resources_base,
        };
        let plan = adapter.plan(&context)?;
        plan.validate()?;

        let expected_loader = request.loader.as_ref().map(|loader| loader.id.as_str());
        let actual_loader = plan.loader.as_ref().map(|loader| loader.id.as_str());
        if expected_loader != actual_loader {
            return Err(InstallError::request(
                "adapter plan loader does not match the request",
            ));
        }
        if plan.instance_id != request.instance_id || plan.game.version != request.game.version {
            return Err(InstallError::request(
                "adapter plan does not match the request instance/version",
            ));
        }
        Ok(plan)
    }

    async fn merge_version(
        &self,
        game: &launcher_metadata::VersionJson,
        resolved: &ResolvedLoader,
    ) -> Result<MergedVersion, InstallError> {
        let mut documents = BTreeMap::new();
        documents.insert(game.id.as_str().to_owned(), game.clone());
        let mut current = game.inherits_from.clone();
        while let Some(parent_id) = current {
            if documents.contains_key(parent_id.as_str()) {
                break;
            }
            let parent = self.metadata.version(&parent_id).await?;
            current = parent.inherits_from.clone();
            documents.insert(parent.id.as_str().to_owned(), parent);
        }
        let overlay = resolved
            .overlay
            .as_ref()
            .map(|overlay| overlay.as_overlay());
        let merged = resolve_version(game, overlay, |id| documents.get(id).cloned())?;
        Ok(merged)
    }

    async fn next_generation(&self, instance_id: &InstanceId) -> Result<u64, InstallError> {
        let paths = self.instances.paths(instance_id)?;
        let pointer = read_active_generation(paths.root())?;
        let manifest = self.instances.get(instance_id).await?;
        let live = pointer
            .map(|pointer| pointer.generation)
            .unwrap_or(0)
            .max(manifest.installation.generation);
        live.checked_add(1)
            .ok_or_else(|| InstallError::request("generation space is exhausted"))
    }

    async fn persist_plan(
        &self,
        plan: &InstallPlan,
        adapter_id: &str,
    ) -> Result<String, InstallError> {
        let installation = InstallationId::new().to_string();
        let now = now_unix();
        let record = InstallationRecord {
            id: installation.clone(),
            instance_id: Some(plan.instance_id.to_string()),
            kind: adapter_id.to_owned(),
            game_version: plan.game.version.clone(),
            loader_id: plan
                .loader
                .as_ref()
                .map(|loader| loader.id.as_str().to_owned()),
            loader_version: plan.loader.as_ref().map(|loader| loader.version.clone()),
            state: InstallationState::Running,
            generation: i64::try_from(plan.generation).map_err(|_| {
                InstallError::request("plan generation does not fit in the database")
            })?,
            plan_json: Some(plan.to_json()?),
            staging_path: None,
            created_at: now,
            updated_at: now,
            started_at: Some(now),
            finished_at: None,
            error: None,
        };
        self.db().installations().insert(&record).await?;

        let mut steps = Vec::with_capacity(plan.steps.len());
        for (ordinal, step) in plan.steps.iter().enumerate() {
            steps.push(InstallationStepRecord {
                id: format!("{installation}-{ordinal:04}"),
                installation_id: installation.clone(),
                ordinal: i64::try_from(ordinal)
                    .map_err(|_| InstallError::request("step ordinal is out of range"))?,
                kind: step_kind(step),
                state: InstallationStepState::Pending,
                payload_json: Some(serde_json::to_string(step).map_err(|error| {
                    InstallError::request(format!("step serialization failed: {error}"))
                })?),
                attempts: 0,
                created_at: now,
                started_at: None,
                finished_at: None,
                error: None,
            });
        }
        if let Err(error) = self.db().installation_steps().insert_many(&steps).await {
            let _ = self.db().installations().delete(&installation).await;
            return Err(error.into());
        }
        Ok(installation)
    }

    async fn preflight(&self, plan: &InstallPlan) -> Result<(), InstallError> {
        let reserve = plan.execution.reserve_bytes;
        for (category, required) in &plan.estimated_by_category {
            if *required == 0 || *category == PlanCategory::Objects {
                // objects share the same volume as the final tree in the default
                // layout; the sum already covers both because the estimate adds it
                // twice, which is conservative
                continue;
            }
            let Some(available) = self
                .storage
                .available_space(category.storage_category())
                .await?
            else {
                continue;
            };
            if *required > available.saturating_sub(reserve) {
                return Err(InstallError::InsufficientSpace {
                    category: category.as_str().to_owned(),
                    required: *required,
                    available,
                    reserve,
                });
            }
        }
        let objects = plan
            .estimated_by_category
            .get(&PlanCategory::Objects)
            .copied()
            .unwrap_or(0);
        if objects > 0
            && let Some(available) = self
                .storage
                .available_space(StorageCategory::Objects)
                .await?
            && objects > available.saturating_sub(reserve)
        {
            return Err(InstallError::InsufficientSpace {
                category: PlanCategory::Objects.as_str().to_owned(),
                required: objects,
                available,
                reserve,
            });
        }
        let scratch = scratch_estimate(plan);
        if scratch > 0
            && let Some(available) = self
                .storage
                .available_space(StorageCategory::Downloads)
                .await?
            && scratch > available.saturating_sub(reserve)
        {
            return Err(InstallError::InsufficientSpace {
                category: "downloads".to_owned(),
                required: scratch,
                available,
                reserve,
            });
        }
        Ok(())
    }

    async fn execute(
        &self,
        installation_id: &str,
        plan: &InstallPlan,
        token: &CancelToken,
        resumed: bool,
    ) -> Result<InstallOutcome, InstallError> {
        let core = self.core_installation(installation_id)?;
        let roots = self.load_roots().await?;
        let run = RunContext {
            installation_id,
            core_installation: core,
            operation: OperationId::new(),
            plan,
            roots: &roots,
            token,
        };

        let mut records = self
            .db()
            .installation_steps()
            .list_for_installation(installation_id)
            .await?;
        if records.len() != plan.steps.len() {
            return Err(InstallError::request(format!(
                "persisted step count {} does not match plan {}",
                records.len(),
                plan.steps.len()
            )));
        }
        let steps: Vec<InstallStep> = records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let json = record
                    .payload_json
                    .as_deref()
                    .ok_or_else(|| InstallError::request(format!("step {index} has no payload")))?;
                serde_json::from_str(json).map_err(|error| {
                    InstallError::request(format!("step {index} payload is invalid: {error}"))
                })
            })
            .collect::<Result<_, _>>()?;

        for record in records.iter_mut() {
            if !matches!(
                record.state,
                InstallationStepState::Completed | InstallationStepState::Skipped
            ) {
                self.set_step_state(record, InstallationStepState::Pending, None)
                    .await?;
            }
        }

        self.drive_instance_if_needed(&plan.instance_id, resumed)
            .await?;

        let mut index = 0usize;
        while index < records.len() {
            if token.is_cancelled() {
                return self.finish_cancelled(&run, &mut records).await;
            }
            if matches!(
                records[index].state,
                InstallationStepState::Completed | InstallationStepState::Skipped
            ) {
                index += 1;
                continue;
            }

            match &steps[index] {
                InstallStep::Download { .. } => {
                    let mut batch: Vec<(usize, String)> = Vec::new();
                    let mut cursor = index;
                    while cursor < records.len()
                        && !matches!(
                            records[cursor].state,
                            InstallationStepState::Completed | InstallationStepState::Skipped
                        )
                    {
                        if let InstallStep::Download { artifact } = &steps[cursor] {
                            batch.push((cursor, artifact.clone()));
                            cursor += 1;
                        } else {
                            break;
                        }
                    }
                    let concurrency = usize::from(plan.execution.concurrency).max(1);
                    let mut start = 0usize;
                    while start < batch.len() {
                        if token.is_cancelled() {
                            return self.finish_cancelled(&run, &mut records).await;
                        }
                        let end = (start + concurrency).min(batch.len());
                        let wave = &batch[start..end];
                        for (wave_index, _) in wave {
                            self.begin_step(&run, &mut records, *wave_index, &steps[*wave_index])
                                .await?;
                        }
                        let futures = wave
                            .iter()
                            .map(|(_, artifact)| self.fetch_artifact(&run, artifact));
                        let results = futures::future::join_all(futures).await;
                        for (position, result) in results.into_iter().enumerate() {
                            let step_index = wave[position].0;
                            match result {
                                Ok(()) => {
                                    self.complete_step(
                                        &run,
                                        &mut records,
                                        step_index,
                                        &steps[step_index],
                                    )
                                    .await?;
                                }
                                Err(InstallError::Cancelled) => {
                                    return self.finish_cancelled(&run, &mut records).await;
                                }
                                Err(error) => {
                                    self.fail_step(
                                        &run,
                                        &mut records,
                                        step_index,
                                        &steps[step_index],
                                        &error,
                                    )
                                    .await?;
                                    self.finish_failed(installation_id, plan, &error).await;
                                    return Err(error);
                                }
                            }
                        }
                        start = end;
                    }
                    index = cursor;
                }
                InstallStep::DownloadAssets { .. } => {
                    let ordinal = ordinal(index)?;
                    self.begin_step(&run, &mut records, index, &steps[index])
                        .await?;
                    let assets = plan.assets_index.as_ref().ok_or_else(|| {
                        InstallError::request("download_assets step has no asset plan")
                    })?;
                    match self.fetch_assets(&run, assets, ordinal).await {
                        Ok(()) => {
                            self.complete_step(&run, &mut records, index, &steps[index])
                                .await?
                        }
                        Err(InstallError::Cancelled) => {
                            return self.finish_cancelled(&run, &mut records).await;
                        }
                        Err(error) => {
                            self.fail_step(&run, &mut records, index, &steps[index], &error)
                                .await?;
                            self.finish_failed(installation_id, plan, &error).await;
                            return Err(error);
                        }
                    }
                    index += 1;
                }
                InstallStep::ExtractNatives { artifacts } => {
                    self.begin_step(&run, &mut records, index, &steps[index])
                        .await?;
                    match self.extract_natives(&run, artifacts).await {
                        Ok(()) => {
                            self.complete_step(&run, &mut records, index, &steps[index])
                                .await?
                        }
                        Err(InstallError::Cancelled) => {
                            return self.finish_cancelled(&run, &mut records).await;
                        }
                        Err(error) => {
                            self.fail_step(&run, &mut records, index, &steps[index], &error)
                                .await?;
                            self.finish_failed(installation_id, plan, &error).await;
                            return Err(error);
                        }
                    }
                    index += 1;
                }
                InstallStep::WriteVersionProfile { .. } => {
                    self.begin_step(&run, &mut records, index, &steps[index])
                        .await?;
                    match self.write_version_profile(&run).await {
                        Ok(()) => {
                            self.complete_step(&run, &mut records, index, &steps[index])
                                .await?
                        }
                        Err(error) => {
                            self.fail_step(&run, &mut records, index, &steps[index], &error)
                                .await?;
                            self.finish_failed(installation_id, plan, &error).await;
                            return Err(error);
                        }
                    }
                    index += 1;
                }
                InstallStep::ExtractInstallerLibraries { libraries } => {
                    self.begin_step(&run, &mut records, index, &steps[index])
                        .await?;
                    match self.extract_installer_libraries(&run, libraries).await {
                        Ok(()) => {
                            self.complete_step(&run, &mut records, index, &steps[index])
                                .await?
                        }
                        Err(InstallError::Cancelled) => {
                            return self.finish_cancelled(&run, &mut records).await;
                        }
                        Err(error) => {
                            self.fail_step(&run, &mut records, index, &steps[index], &error)
                                .await?;
                            self.finish_failed(installation_id, plan, &error).await;
                            return Err(error);
                        }
                    }
                    index += 1;
                }
                InstallStep::ApplyProfile { loader } => {
                    let error =
                        InstallError::unsupported(format!("apply_profile for loader `{loader}`"));
                    self.begin_step(&run, &mut records, index, &steps[index])
                        .await?;
                    self.fail_step(&run, &mut records, index, &steps[index], &error)
                        .await?;
                    self.finish_failed(installation_id, plan, &error).await;
                    return Err(error);
                }
                InstallStep::RunProcessor { processor } => {
                    self.begin_step(&run, &mut records, index, &steps[index])
                        .await?;
                    match self.run_processor(&run, processor).await {
                        Ok(()) => {
                            self.complete_step(&run, &mut records, index, &steps[index])
                                .await?
                        }
                        Err(InstallError::Cancelled) => {
                            return self.finish_cancelled(&run, &mut records).await;
                        }
                        Err(error) => {
                            self.fail_step(&run, &mut records, index, &steps[index], &error)
                                .await?;
                            self.finish_failed(installation_id, plan, &error).await;
                            return Err(error);
                        }
                    }
                    index += 1;
                }
                InstallStep::Verify {
                    artifacts,
                    include_assets,
                } => {
                    self.begin_step(&run, &mut records, index, &steps[index])
                        .await?;
                    let result = async {
                        let current = self
                            .instances
                            .get(&plan.instance_id)
                            .await?
                            .installation
                            .status;
                        if matches!(
                            current,
                            InstanceState::Resolving | InstanceState::Downloading
                        ) {
                            self.drive_instance(&plan.instance_id, InstanceState::Installing)
                                .await?;
                        }
                        if current != InstanceState::Verifying {
                            self.drive_instance(&plan.instance_id, InstanceState::Verifying)
                                .await?;
                        }
                        self.verify_all(&run, artifacts, *include_assets).await
                    }
                    .await;
                    match result {
                        Ok(()) => {
                            self.complete_step(&run, &mut records, index, &steps[index])
                                .await?
                        }
                        Err(error) => {
                            self.fail_step(&run, &mut records, index, &steps[index], &error)
                                .await?;
                            self.finish_failed(installation_id, plan, &error).await;
                            return Err(error);
                        }
                    }
                    index += 1;
                }
                InstallStep::Commit { .. } => {
                    self.begin_step(&run, &mut records, index, &steps[index])
                        .await?;
                    self.drive_instance(&plan.instance_id, InstanceState::Verifying)
                        .await?;
                    match self.commit_step(&run).await {
                        Ok(mut outcome) => {
                            self.complete_step(&run, &mut records, index, &steps[index])
                                .await?;
                            outcome.resumed = resumed;
                            return Ok(outcome);
                        }
                        Err(error) => {
                            self.fail_step(&run, &mut records, index, &steps[index], &error)
                                .await?;
                            self.finish_failed(installation_id, plan, &error).await;
                            return Err(error);
                        }
                    }
                }
            }
        }

        Err(InstallError::request("plan finished without a commit step"))
    }
    async fn load_roots(&self) -> Result<Roots, InstallError> {
        Ok(Roots {
            libraries: self.category_root(StorageCategory::Libraries).await?,
            assets: self.category_root(StorageCategory::Assets).await?,
            versions: self.category_root(StorageCategory::Versions).await?,
            downloads: self.category_root(StorageCategory::Downloads).await?,
            natives: self.category_root(StorageCategory::Natives).await?,
        })
    }

    async fn category_root(&self, category: StorageCategory) -> Result<PathBuf, InstallError> {
        Ok(self.storage.category_root(category).await?)
    }

    async fn fetch_artifact(
        &self,
        run: &RunContext<'_>,
        artifact_id: &str,
    ) -> Result<(), InstallError> {
        if run.token.is_cancelled() {
            return Err(InstallError::Cancelled);
        }
        let artifact = run.plan.artifact(artifact_id).ok_or_else(|| {
            InstallError::request(format!("plan has no artifact `{artifact_id}`"))
        })?;
        if artifact.sidecar.is_some() {
            return self.fetch_sidecar_artifact(run, artifact).await;
        }
        let final_path = final_path(run.roots, artifact)?;
        if self
            .artifact_present(artifact, &final_path, run.plan.execution.verify_existing)
            .await?
        {
            return Ok(());
        }

        let primary = artifact.primary_hash().ok_or_else(|| {
            InstallError::request(format!("artifact `{artifact_id}` has no hash"))
        })?;
        let content_hash = primary.to_content_hash()?;
        let cas = self.storage.cas();
        let linked = cas
            .verify_and_link_many(
                &content_hash,
                std::slice::from_ref(&final_path),
                LinkPolicy::Auto,
            )
            .await?;
        if linked.is_some() {
            return Ok(());
        }

        let temp = scratch_path(
            run.roots,
            &run.plan.instance_id,
            &format!("artifact-{artifact_id}"),
        )?;
        if let Some(parent) = temp.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                InstallError::Storage(Box::new(launcher_storage::StorageError::io(parent, error)))
            })?;
        }

        let mut task = DownloadTask::new(artifact.url.as_str(), temp.clone())
            .with_priority(artifact.priority.download_priority());
        if let Some(size) = artifact.size {
            task = task.with_expected_size(size);
        }
        for hash in &artifact.hashes {
            match hash.algorithm {
                HashAlgorithm::Sha1 => task = task.with_expected_sha1(hash.hex.clone()),
                HashAlgorithm::Sha256 => task = task.with_expected_sha256(hash.hex.clone()),
                HashAlgorithm::Sha512 | HashAlgorithm::Md5 => {}
            }
        }
        let task_id = self.downloads.enqueue(task).await?;
        self.publish(DomainEvent::DownloadStarted {
            context: run.event_context(),
            task_id: task_id.clone(),
            total: artifact.size.unwrap_or(0),
        });

        let state = tokio::select! {
            result = self.downloads.wait(&task_id) => result?,
            () = run.token.cancelled() => {
                let _ = self.downloads.cancel(&task_id).await;
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(InstallError::Cancelled);
            }
        };
        match state {
            DownloadState::Completed => {}
            DownloadState::Cancelled => {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(InstallError::Cancelled);
            }
            other => {
                let _ = tokio::fs::remove_file(&temp).await;
                let detail = self
                    .downloads
                    .snapshot(&task_id)
                    .await
                    .and_then(|progress| progress.error)
                    .unwrap_or_else(|| "download failed".to_owned());
                return Err(InstallError::Download {
                    category: InstallErrorCategory::Download,
                    message: format!(
                        "task `{task_id}` for `{artifact_id}` ended in state `{}`: {detail}",
                        other.as_str()
                    ),
                    recoverable: true,
                });
            }
        }

        self.verify_file_at(&temp, artifact.size, &artifact.hashes)
            .await?;
        let record = cas.put_file(&temp, Some(&content_hash)).await?;
        cas.link_record_many(&record, std::slice::from_ref(&final_path), LinkPolicy::Auto)
            .await?;
        if artifact.role == ArtifactRole::AssetIndex {
            let Some(assets) = run.plan.assets_index.as_ref() else {
                return Err(InstallError::request(
                    "asset index artifact exists without an asset plan",
                ));
            };
            let assets_root = run.roots.assets.clone();
            let index_id = assets.index_id.clone();
            tokio::task::spawn_blocking(move || {
                storage_assets::load_index(&assets_root, &index_id)
            })
            .await
            .map_err(|error| {
                InstallError::request(format!("asset index validation join failed: {error}"))
            })??;
        }
        let _ = tokio::fs::remove_file(&temp).await;
        self.publish(DomainEvent::DownloadCompleted {
            context: run.event_context(),
            task_id,
            bytes: u64::try_from(record.size).unwrap_or(0),
        });
        Ok(())
    }

    /// Fetch a hashless loader artifact through its Maven sidecar.
    ///
    /// The sidecar is external, mutable metadata, so it is fetched on every attempt
    /// (including a resume) and never stored in the plan. The jar is verified against
    /// the sidecar digest, then our own SHA-256 becomes the CAS identity.
    async fn fetch_sidecar_artifact(
        &self,
        run: &RunContext<'_>,
        artifact: &PlannedArtifact,
    ) -> Result<(), InstallError> {
        let sidecar = artifact.sidecar.as_ref().ok_or_else(|| {
            InstallError::request(format!("artifact `{}` has no sidecar", artifact.id))
        })?;
        let expected = self.fetch_sidecar_digest(run, artifact, sidecar).await?;
        let expected_planned = PlannedHash::new(expected.algorithm, &expected.hex)?;
        let final_path = final_path(run.roots, artifact)?;
        if artifact_present_at(
            &final_path,
            artifact.size,
            run.plan.execution.verify_existing,
            std::slice::from_ref(&expected_planned),
        )
        .await?
        {
            return Ok(());
        }

        let temp = scratch_path(
            run.roots,
            &run.plan.instance_id,
            &format!("artifact-{}", artifact.id),
        )?;
        if let Some(parent) = temp.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                InstallError::Storage(Box::new(launcher_storage::StorageError::io(parent, error)))
            })?;
        }

        let mut task = DownloadTask::new(artifact.url.as_str(), temp.clone())
            .with_priority(artifact.priority.download_priority());
        if let Some(size) = artifact.size {
            task = task.with_expected_size(size);
        }
        task = match expected.algorithm {
            HashAlgorithm::Sha1 => task.with_expected_sha1(expected.hex.clone()),
            HashAlgorithm::Sha256 => task.with_expected_sha256(expected.hex.clone()),
            HashAlgorithm::Sha512 | HashAlgorithm::Md5 => task,
        };
        let task_id = self.downloads.enqueue(task).await?;
        self.publish(DomainEvent::DownloadStarted {
            context: run.event_context(),
            task_id: task_id.clone(),
            total: artifact.size.unwrap_or(0),
        });

        let state = tokio::select! {
            result = self.downloads.wait(&task_id) => result?,
            () = run.token.cancelled() => {
                let _ = self.downloads.cancel(&task_id).await;
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(InstallError::Cancelled);
            }
        };
        match state {
            DownloadState::Completed => {}
            DownloadState::Cancelled => {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(InstallError::Cancelled);
            }
            other => {
                let _ = tokio::fs::remove_file(&temp).await;
                let detail = self
                    .downloads
                    .snapshot(&task_id)
                    .await
                    .and_then(|progress| progress.error)
                    .unwrap_or_else(|| "download failed".to_owned());
                return Err(InstallError::Download {
                    category: InstallErrorCategory::Download,
                    message: format!(
                        "task `{task_id}` for `{}` ended in state `{}`: {detail}",
                        artifact.id,
                        other.as_str()
                    ),
                    recoverable: true,
                });
            }
        }

        self.verify_file_at(
            &temp,
            artifact.size,
            std::slice::from_ref(&expected_planned),
        )
        .await?;
        let sha256 = self.hash_path(&temp, HashAlgorithm::Sha256).await?;
        let identity = ContentHash::new(HashAlgorithm::Sha256, &sha256).map_err(|error| {
            InstallError::Integrity {
                artifact: artifact.id.clone(),
                expected: "a SHA-256 identity".to_owned(),
                actual: error.to_string(),
            }
        })?;
        let cas = self.storage.cas();
        let record = cas.put_file(&temp, Some(&identity)).await?;
        cas.link_record_many(&record, std::slice::from_ref(&final_path), LinkPolicy::Auto)
            .await?;

        // the plan cannot carry a digest that only exists after the download, so
        // the identity is referenced here instead of in the commit step
        let manager = ReferenceManager::new(self.db().clone());
        let owner = ReferenceOwner::instance(&run.plan.instance_id);
        self.add_reference(&manager, &owner, &identity, artifact.role.as_str())
            .await;

        let _ = tokio::fs::remove_file(&temp).await;
        self.publish(DomainEvent::DownloadCompleted {
            context: run.event_context(),
            task_id,
            bytes: u64::try_from(record.size).unwrap_or(0),
        });
        Ok(())
    }

    /// Fetch a Maven `.sha1` sidecar and return the digest it carries.
    async fn fetch_sidecar_digest(
        &self,
        run: &RunContext<'_>,
        artifact: &PlannedArtifact,
        sidecar: &crate::plan::PlannedSidecar,
    ) -> Result<ContentHash, InstallError> {
        let url = sidecar.url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(InstallError::request(format!(
                "sidecar url for `{}` is not http(s)",
                artifact.id
            )));
        }
        let temp = scratch_path(
            run.roots,
            &run.plan.instance_id,
            &format!("sidecar-{}", artifact.id),
        )?;
        if let Some(parent) = temp.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                InstallError::Storage(Box::new(launcher_storage::StorageError::io(parent, error)))
            })?;
        }
        let task = DownloadTask::new(url, temp.clone()).with_priority(DownloadPriority::Critical);
        let task_id = self.downloads.enqueue(task).await?;
        let state = tokio::select! {
            result = self.downloads.wait(&task_id) => result?,
            () = run.token.cancelled() => {
                let _ = self.downloads.cancel(&task_id).await;
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(InstallError::Cancelled);
            }
        };
        if state != DownloadState::Completed {
            let _ = tokio::fs::remove_file(&temp).await;
            if state == DownloadState::Cancelled {
                return Err(InstallError::Cancelled);
            }
            let detail = self
                .downloads
                .snapshot(&task_id)
                .await
                .and_then(|progress| progress.error)
                .unwrap_or_else(|| "download failed".to_owned());
            return Err(InstallError::Download {
                category: InstallErrorCategory::Download,
                message: format!(
                    "sidecar for `{}` ended in state `{}`: {detail}",
                    artifact.id,
                    state.as_str()
                ),
                recoverable: true,
            });
        }

        let metadata = tokio::fs::metadata(&temp).await.map_err(|error| {
            InstallError::Storage(Box::new(launcher_storage::StorageError::io(&temp, error)))
        })?;
        if metadata.len() > MAX_SIDECAR_BYTES {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(InstallError::Integrity {
                artifact: artifact.id.clone(),
                expected: format!("a sidecar of at most {MAX_SIDECAR_BYTES} bytes"),
                actual: format!("{} bytes", metadata.len()),
            });
        }
        let bytes = tokio::fs::read(&temp).await.map_err(|error| {
            InstallError::Storage(Box::new(launcher_storage::StorageError::io(&temp, error)))
        })?;
        let _ = tokio::fs::remove_file(&temp).await;
        let text = std::str::from_utf8(&bytes).map_err(|_| InstallError::Integrity {
            artifact: artifact.id.clone(),
            expected: "a hex digest in the sidecar".to_owned(),
            actual: "non-UTF-8 bytes".to_owned(),
        })?;
        ContentHash::new(sidecar.algorithm, text.trim()).map_err(|error| InstallError::Integrity {
            artifact: artifact.id.clone(),
            expected: format!("a {} digest in the sidecar", sidecar.algorithm),
            actual: error.to_string(),
        })
    }

    async fn hash_path(
        &self,
        path: &Path,
        algorithm: HashAlgorithm,
    ) -> Result<String, InstallError> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || hash_file(algorithm, &path))
            .await
            .map_err(|error| InstallError::request(format!("hash join failed: {error}")))?
            .map_err(InstallError::from)
    }

    /// Materialize every planned asset object with bounded concurrency.
    ///
    /// Objects are grouped by digest before scheduling, so a digest that is
    /// referenced by several logical names is transferred only once and then
    /// linked into every path that needs it. A shared abort token turns the
    /// first hard error (or a user cancel) into a prompt stop for every
    /// in-flight transfer; the loop keeps draining until the buffer is empty so
    /// no task is simply dropped while the manager still owns it.
    async fn fetch_assets(
        &self,
        run: &RunContext<'_>,
        assets: &PlannedAssets,
        ordinal: u64,
    ) -> Result<(), InstallError> {
        let total = u64::try_from(assets.objects.len()).unwrap_or(u64::MAX);
        let concurrency = usize::from(run.plan.execution.concurrency).clamp(1, 32);
        let groups = group_assets(&assets.objects);
        // at most ~100 progress events, plus the final one
        let progress_step = (total / 100).max(1);
        let abort = CancelToken::new();
        let mut completed = 0u64;
        let mut failure: Option<InstallError> = None;

        let stream = futures::stream::iter(0..groups.len())
            .map(|slot| self.fetch_asset_group(run, &groups[slot], &abort))
            .buffer_unordered(concurrency);
        futures::pin_mut!(stream);

        while let Some(result) = stream.next().await {
            match result {
                Ok(handled) => {
                    completed = completed.saturating_add(handled);
                    if completed >= total || completed.is_multiple_of(progress_step) {
                        self.emit(InstallEvent::StepProgress {
                            installation_id: run.installation_id.to_owned(),
                            ordinal,
                            step: "download_assets".to_owned(),
                            progress: Progress::new(completed.min(total), total),
                        });
                    }
                }
                // the cancel path already cleaned its own task and temp file; the
                // first hard error (if any) decides what this step returns
                Err(InstallError::Cancelled) => {}
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(error);
                        abort.cancel();
                    }
                }
            }
        }

        if run.token.is_cancelled() {
            return Err(InstallError::Cancelled);
        }
        if let Some(error) = failure {
            return Err(error);
        }
        if completed != total {
            // every group returns either a count or Err, so this only guards
            // against a logic bug rather than reporting a partial success
            return Err(InstallError::Cancelled);
        }

        let game_dir = if assets.layout == PlanAssetLayout::Objects {
            None
        } else {
            let manifest = self.instances.get(&run.plan.instance_id).await?;
            Some(
                self.instances
                    .paths(&run.plan.instance_id)?
                    .game_dir_for(&manifest.paths.game_directory)?,
            )
        };
        crate::assets::materialize_legacy(
            &run.roots.assets,
            game_dir.as_deref(),
            &assets.index_id,
            assets.layout,
        )
        .await
    }

    /// Fetch (or reuse) one digest and link every logical path that needs it.
    async fn fetch_asset_group(
        &self,
        run: &RunContext<'_>,
        group: &[&PlannedAssetRef],
        abort: &CancelToken,
    ) -> Result<u64, InstallError> {
        let Some(object) = group.first().copied() else {
            return Ok(0);
        };
        if run.token.is_cancelled() || abort.is_cancelled() {
            return Err(InstallError::Cancelled);
        }

        let mut missing: Vec<PathBuf> = Vec::with_capacity(group.len());
        for entry in group {
            let path = crate::assets::asset_path(&run.roots.assets, entry)?;
            let present = artifact_present_at(
                &path,
                Some(entry.size),
                run.plan.execution.verify_existing,
                std::slice::from_ref(&entry.hash),
            )
            .await?;
            if !present {
                missing.push(path);
            }
        }
        let handled = u64::try_from(group.len()).unwrap_or(u64::MAX);
        if missing.is_empty() {
            return Ok(handled);
        }

        let hash = object.hash.to_content_hash()?;
        let cas = self.storage.cas();
        let destinations: Vec<&Path> = missing.iter().map(PathBuf::as_path).collect();
        let linked = cas
            .verify_and_link_many(&hash, destinations, LinkPolicy::Auto)
            .await?;
        if linked.is_some() {
            return Ok(handled);
        }

        let temp = scratch_path(
            run.roots,
            &run.plan.instance_id,
            &format!("asset-{}", object.hash.hex),
        )?;
        if let Some(parent) = temp.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                InstallError::Storage(Box::new(launcher_storage::StorageError::io(parent, error)))
            })?;
        }
        // assets are install-critical: a background queue must not starve them
        let task = DownloadTask::new(object.url.as_str(), temp.clone())
            .with_expected_size(object.size)
            .with_expected_sha1(object.hash.hex.clone())
            .with_priority(DownloadPriority::Normal);
        let task_id = self.downloads.enqueue(task).await?;
        let state = tokio::select! {
            result = self.downloads.wait(&task_id) => result?,
            () = run.token.cancelled() => {
                self.cancel_asset_transfer(&task_id, &temp).await;
                return Err(InstallError::Cancelled);
            }
            () = abort.cancelled() => {
                self.cancel_asset_transfer(&task_id, &temp).await;
                return Err(InstallError::Cancelled);
            }
        };

        let result = async {
            if state != DownloadState::Completed {
                if state == DownloadState::Cancelled {
                    return Err(InstallError::Cancelled);
                }
                let detail = self
                    .downloads
                    .snapshot(&task_id)
                    .await
                    .and_then(|progress| progress.error)
                    .unwrap_or_else(|| "download failed".to_owned());
                return Err(InstallError::Download {
                    category: InstallErrorCategory::Download,
                    message: format!(
                        "asset `{}` ended in state `{}`: {detail}",
                        object.logical,
                        state.as_str()
                    ),
                    recoverable: true,
                });
            }
            self.verify_file_at(&temp, Some(object.size), std::slice::from_ref(&object.hash))
                .await?;
            let record = cas.put_file(&temp, Some(&hash)).await?;
            cas.link_record_many(&record, &missing, LinkPolicy::Auto)
                .await?;
            Ok(())
        }
        .await;
        let _ = tokio::fs::remove_file(&temp).await;
        result?;
        Ok(handled)
    }

    /// Stop one asset transfer and remove its scratch file.
    async fn cancel_asset_transfer(&self, task_id: &str, temp: &Path) {
        let _ = self.downloads.cancel(task_id).await;
        // for an active transfer cancel only flips the control flag; waiting for
        // the terminal state makes the temp/.part cleanup deterministic
        let _ = self.downloads.wait(task_id).await;
        let _ = tokio::fs::remove_file(temp).await;
    }

    async fn extract_natives(
        &self,
        run: &RunContext<'_>,
        artifacts: &[String],
    ) -> Result<(), InstallError> {
        let mut specs = Vec::with_capacity(artifacts.len());
        for id in artifacts {
            let artifact = run
                .plan
                .artifact(id)
                .ok_or_else(|| InstallError::request(format!("native step references `{id}`")))?;
            if artifact.role != ArtifactRole::Native {
                return Err(InstallError::request(format!(
                    "extract step references non-native `{id}`"
                )));
            }
            let mut spec = NativeJarSpec::new(final_path(run.roots, artifact)?);
            if let Some(extract) = &artifact.extract {
                for prefix in &extract.excludes {
                    spec = spec.exclude(prefix.clone());
                }
            }
            specs.push(spec);
        }
        let natives_root = run.roots.natives.clone();
        let instance = run.plan.instance_id.clone();
        let extracted = tokio::task::spawn_blocking(move || -> Result<usize, InstallError> {
            let workspace = NativeWorkspace::create(&natives_root, &instance, "install")?;
            let report = workspace.extract(&specs, NativeLimits::default())?;
            Ok(report.extracted.len())
        })
        .await
        .map_err(|error| {
            InstallError::request(format!("native extraction join failed: {error}"))
        })??;
        tracing::debug!(
            instance = %run.plan.instance_id,
            extracted,
            "native jars are readable and path-safe"
        );
        Ok(())
    }

    /// Run one installer processor through the real processor engine.
    async fn run_processor(
        &self,
        run: &RunContext<'_>,
        processor: &str,
    ) -> Result<(), InstallError> {
        let plan = run.plan;
        let index = processor_index(processor).ok_or_else(|| {
            InstallError::request(format!("processor step `{processor}` has no numeric index"))
        })?;
        let loader = plan
            .loader
            .as_ref()
            .map(|loader| loader.id.as_str().to_owned())
            .unwrap_or_else(|| "loader".to_owned());
        if !plan.execution.processors.enabled {
            let processors = plan
                .steps
                .iter()
                .filter(|step| matches!(step, InstallStep::RunProcessor { .. }))
                .count();
            return Err(InstallError::ProcessorConsentRequired { loader, processors });
        }
        let installer = plan
            .installer
            .as_ref()
            .ok_or_else(|| InstallError::request("processor step has no installer in the plan"))?;
        let installers_root = self.category_root(StorageCategory::Installers).await?;
        let installer_path = safe_join(&installers_root, Path::new(&installer.relative_path))
            .map_err(|error| InstallError::request(format!("installer path is unsafe: {error}")))?;
        let actual = self.hash_path(&installer_path, HashAlgorithm::Sha1).await?;
        if !actual.eq_ignore_ascii_case(&installer.sha1.hex) {
            return Err(InstallError::Integrity {
                artifact: installer.relative_path.clone(),
                expected: format!("sha1:{}", installer.sha1.hex),
                actual: format!("sha1:{actual}"),
            });
        }
        let archive = InstallerArchive::from_reader(
            std::fs::File::open(&installer_path).map_err(|error| {
                InstallError::Storage(Box::new(launcher_storage::StorageError::io(
                    &installer_path,
                    error,
                )))
            })?,
        )?;

        let side = match plan.side {
            InstallSide::Client => ProcessorSide::Client,
            InstallSide::Server => ProcessorSide::Server,
        };
        let specs = archive.install_profile().processor_specs(side)?;
        if !specs.iter().any(|spec| spec.index == index) {
            return Err(InstallError::request(format!(
                "plan processor `{processor}` is not in the installer for the {} side",
                plan.side.as_str()
            )));
        }

        let jar_role = match plan.side {
            InstallSide::Client => ArtifactRole::Client,
            InstallSide::Server => ArtifactRole::Server,
        };
        let minecraft = plan
            .artifacts
            .iter()
            .find(|artifact| artifact.role == jar_role)
            .ok_or_else(|| InstallError::request("processor step needs the installed game jar"))?;
        let minecraft_jar = final_path(run.roots, minecraft)?;

        let java = plan.execution.processor_java.as_deref().ok_or_else(|| {
            InstallError::request("processor step has no Java executable in the plan")
        })?;
        let java = PathBuf::from(java);
        if !java.is_absolute() {
            return Err(InstallError::request(
                "processor Java executable must be an absolute path",
            ));
        }

        // the processor journal and verified outputs must survive a restart, so
        // the staging root itself stays under the instance. Only the per-run
        // scratch (JVM temp) moves to the cache and is leased for the run.
        let staging = self.processor_staging(plan, run.installation_id)?;
        tokio::fs::create_dir_all(&staging).await.map_err(|error| {
            InstallError::Storage(Box::new(launcher_storage::StorageError::io(
                &staging, error,
            )))
        })?;
        let scratch = self.processor_scratch()?;
        let _scratch_lease = scratch.lease()?;
        let scratch_path = scratch.path().to_path_buf();

        let policy = ProcessorPolicy::consent()
            .with_network(plan.execution.processors.allow_network)
            .with_max_runtime(std::time::Duration::from_secs(
                plan.execution.processors.max_runtime_secs.max(1),
            ));
        let policy = match plan.execution.processors.max_memory_bytes {
            Some(limit) => policy.with_memory_limit(limit),
            None => policy,
        };

        let input = crate::processor::ProcessorInput::new(
            archive,
            &installer_path,
            side,
            &staging,
            &minecraft_jar,
            &plan.game.version,
            &java,
        )
        .with_policy(policy)
        .with_downloads(Arc::new(self.downloads.clone()), self.storage.cas().clone())
        .with_library_roots(vec![run.roots.libraries.clone()])
        .with_indices([index])
        .with_scratch(&scratch_path);

        tracing::debug!(
            instance = %plan.instance_id,
            processor = index,
            loader,
            "running installer processor"
        );
        let report = match self.processors.run(input, run.token.clone()).await {
            Ok(report) => report,
            Err(crate::processor::ProcessorError::Denied(
                crate::processor::ProcessorDenied::PolicyDisabled,
            )) => {
                let processors = plan
                    .steps
                    .iter()
                    .filter(|step| matches!(step, InstallStep::RunProcessor { .. }))
                    .count();
                return Err(InstallError::ProcessorConsentRequired { loader, processors });
            }
            Err(crate::processor::ProcessorError::Cancelled { .. }) => {
                return Err(InstallError::Cancelled);
            }
            Err(error) => return Err(error.into()),
        };
        let step = report
            .steps
            .iter()
            .find(|step| step.index == index)
            .ok_or_else(|| {
                InstallError::request(format!(
                    "processor engine reported no step for processor `{index}`"
                ))
            })?;
        self.install_processor_outputs(run, &staging, &step.outputs)
            .await?;
        Ok(())
    }

    /// Extract installer-embedded jars into the global libraries tree.
    async fn extract_installer_libraries(
        &self,
        run: &RunContext<'_>,
        libraries: &[String],
    ) -> Result<(), InstallError> {
        if libraries.is_empty() {
            return Ok(());
        }
        let installer = run.plan.installer.as_ref().ok_or_else(|| {
            InstallError::request("embedded libraries need the installer in the plan")
        })?;
        let installers_root = self.category_root(StorageCategory::Installers).await?;
        let installer_path = safe_join(&installers_root, Path::new(&installer.relative_path))
            .map_err(|error| InstallError::request(format!("installer path is unsafe: {error}")))?;
        let actual = self.hash_path(&installer_path, HashAlgorithm::Sha1).await?;
        if !actual.eq_ignore_ascii_case(&installer.sha1.hex) {
            return Err(InstallError::Integrity {
                artifact: installer.relative_path.clone(),
                expected: format!("sha1:{}", installer.sha1.hex),
                actual: format!("sha1:{actual}"),
            });
        }

        let wanted: Vec<&crate::plan::PlannedEmbeddedLibrary> = run
            .plan
            .embedded_libraries
            .iter()
            .filter(|library| libraries.contains(&library.id))
            .collect();
        if wanted.len() != libraries.len() {
            return Err(InstallError::request(
                "extract step references a library the plan does not know",
            ));
        }
        let specs: Vec<(String, String, Option<u64>)> = wanted
            .iter()
            .map(|library| {
                (
                    library.relative_path.clone(),
                    library.sha1.hex.clone(),
                    library.size,
                )
            })
            .collect();

        let libraries_root = run.roots.libraries.clone();
        let scratch = self.install_scratch()?;
        let _scratch_lease = scratch.lease()?;
        let scratch_root = scratch.path().to_path_buf();
        let staged = {
            let installer_path = installer_path.clone();
            let scratch_root = scratch_root.clone();
            tokio::task::spawn_blocking(move || {
                extract_embedded_entries(&installer_path, &scratch_root, &specs)
            })
            .await
            .map_err(|error| {
                InstallError::request(format!("embedded extraction join failed: {error}"))
            })??
        };

        let cas = self.storage.cas();
        let manager = ReferenceManager::new(self.db().clone());
        let owner = ReferenceOwner::instance(&run.plan.instance_id);
        for (relative, temp) in staged {
            let sha256 = self.hash_path(&temp, HashAlgorithm::Sha256).await?;
            let identity = ContentHash::new(HashAlgorithm::Sha256, &sha256).map_err(|error| {
                InstallError::Integrity {
                    artifact: relative.clone(),
                    expected: "a SHA-256 identity".to_owned(),
                    actual: error.to_string(),
                }
            })?;
            let record = cas.put_file(&temp, Some(&identity)).await?;
            let target = safe_join(&libraries_root, Path::new(&relative)).map_err(|error| {
                InstallError::request(format!("embedded library path is unsafe: {error}"))
            })?;
            cas.link_record_many(&record, std::slice::from_ref(&target), LinkPolicy::Auto)
                .await?;
            self.add_reference(&manager, &owner, &identity, "embedded-library")
                .await;
            let _ = tokio::fs::remove_file(&temp).await;
        }
        // the TempDirGuard drops the scratch tree on success and on failure
        Ok(())
    }

    /// Copy verified processor outputs into the libraries tree (and the profile dir).
    async fn install_processor_outputs(
        &self,
        run: &RunContext<'_>,
        staging: &Path,
        outputs: &[ProcessorReportOutput],
    ) -> Result<(), InstallError> {
        if outputs.is_empty() {
            return Ok(());
        }
        // processor output paths come back canonicalised; compare against the same
        // canonical form, but keep the plain staging root for JVM arguments
        let staging_libraries =
            launcher_utils::canonicalize_within(staging, staging.join("libraries")).map_err(
                |error| InstallError::request(format!("staging libraries path is unsafe: {error}")),
            )?;
        let staging_canonical = launcher_utils::canonicalize_within(staging, staging)
            .map_err(|error| InstallError::request(format!("staging path is unsafe: {error}")))?;
        let profile_dir = profile_directory(run.plan, &run.roots.versions)?;
        let cas = self.storage.cas();
        let manager = ReferenceManager::new(self.db().clone());
        let owner = ReferenceOwner::instance(&run.plan.instance_id);
        for output in outputs {
            if let Ok(relative) = output.path.strip_prefix(&staging_libraries) {
                let target = safe_join(&run.roots.libraries, relative).map_err(|error| {
                    InstallError::request(format!("processor output path is unsafe: {error}"))
                })?;
                let sha256 = self.hash_path(&output.path, HashAlgorithm::Sha256).await?;
                let identity =
                    ContentHash::new(HashAlgorithm::Sha256, &sha256).map_err(|error| {
                        InstallError::Integrity {
                            artifact: relative.display().to_string(),
                            expected: "a SHA-256 identity".to_owned(),
                            actual: error.to_string(),
                        }
                    })?;
                let record = cas.put_file(&output.path, Some(&identity)).await?;
                cas.link_record_many(&record, std::slice::from_ref(&target), LinkPolicy::Auto)
                    .await?;
                self.add_reference(&manager, &owner, &identity, "processor-output")
                    .await;
                continue;
            }
            let relative = output.path.strip_prefix(&staging_canonical).map_err(|_| {
                InstallError::Integrity {
                    artifact: output.path.display().to_string(),
                    expected: "an output under the processor staging root".to_owned(),
                    actual: "outside the staging root".to_owned(),
                }
            })?;
            let target = safe_join(&profile_dir, relative).map_err(|error| {
                InstallError::request(format!("processor output path is unsafe: {error}"))
            })?;
            let source = output.path.clone();
            tokio::task::spawn_blocking(move || launcher_utils::copy_atomic(&source, &target))
                .await
                .map_err(|error| {
                    InstallError::request(format!("processor output copy join failed: {error}"))
                })??;
        }
        Ok(())
    }

    fn cache_namespace(&self, preset: CachePreset) -> Result<CacheNamespace, InstallError> {
        let cache = self.cache.as_ref().ok_or_else(|| {
            InstallError::request("the install cache is not available for staging scratch")
        })?;
        Ok(cache.preset(preset)?)
    }

    fn processor_scratch(&self) -> Result<TempDirGuard, InstallError> {
        Ok(self
            .cache_namespace(CachePreset::ProcessorStaging)?
            .temp_dir("processor-run")?)
    }

    fn install_scratch(&self) -> Result<TempDirGuard, InstallError> {
        Ok(self
            .cache_namespace(CachePreset::InstallStaging)?
            .temp_dir("installer-extract")?)
    }

    fn processor_staging(
        &self,
        plan: &InstallPlan,
        installation_id: &str,
    ) -> Result<PathBuf, InstallError> {
        let paths = self.instances.paths(&plan.instance_id)?;
        Ok(paths
            .root()
            .join(".install")
            .join(installation_id)
            .join("processors"))
    }

    /// Remove the persistent processor staging directory after a successful commit.
    async fn cleanup_processor_staging(&self, plan: &InstallPlan, installation_id: &str) {
        let Ok(staging) = self.processor_staging(plan, installation_id) else {
            return;
        };
        let root = staging
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| staging.clone());
        match tokio::fs::remove_dir_all(&root).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    instance = %plan.instance_id,
                    path = %root.display(),
                    %error,
                    "could not remove processor staging directory"
                );
            }
        }
    }

    async fn write_version_profile(&self, run: &RunContext<'_>) -> Result<(), InstallError> {
        let profile = &run.plan.profile;
        let location = match profile.kind {
            ProfileKind::Vanilla => VersionLocation::vanilla(profile.id.as_str())?,
            ProfileKind::Derived => {
                let loader = profile
                    .loader
                    .as_deref()
                    .ok_or_else(|| InstallError::request("derived profile has no loader id"))?;
                VersionLocation::derived(loader, profile.id.as_str())?
            }
        };
        versions::store(
            &run.roots.versions,
            &location,
            profile.raw_json.as_bytes(),
            profile.source.as_str(),
        )?;
        Ok(())
    }

    async fn verify_all(
        &self,
        run: &RunContext<'_>,
        artifacts: &[String],
        include_assets: bool,
    ) -> Result<(), InstallError> {
        for id in artifacts {
            let artifact = run
                .plan
                .artifact(id)
                .ok_or_else(|| InstallError::request(format!("verify step references `{id}`")))?;
            let path = final_path(run.roots, artifact)?;
            if artifact.sidecar.is_some() {
                // the sidecar digest is external and the plan cannot carry our
                // post-download SHA-256, so verify that the file still hashes to an
                // object the CAS actually holds
                let digest = self.hash_path(&path, HashAlgorithm::Sha256).await?;
                let identity =
                    ContentHash::new(HashAlgorithm::Sha256, &digest).map_err(|error| {
                        InstallError::Integrity {
                            artifact: id.clone(),
                            expected: "a SHA-256 identity".to_owned(),
                            actual: error.to_string(),
                        }
                    })?;
                if !self.storage.cas().verify(&identity).await? {
                    return Err(InstallError::Integrity {
                        artifact: id.clone(),
                        expected: "a CAS object for the downloaded bytes".to_owned(),
                        actual: "the CAS object is missing or altered".to_owned(),
                    });
                }
                continue;
            }
            self.verify_file_at(&path, artifact.size, &artifact.hashes)
                .await?;
        }
        if include_assets && let Some(assets) = &run.plan.assets_index {
            crate::assets::verify_assets(&run.roots.assets, assets).await?;
        }
        Ok(())
    }

    async fn commit_step(&self, run: &RunContext<'_>) -> Result<InstallOutcome, InstallError> {
        let (state_bytes, runtime_bytes) =
            self.installed_documents(run.plan, run.installation_id, &run.roots.versions)?;
        let paths = self.instances.paths(&run.plan.instance_id)?;
        let manager = TransactionManager::new(self.db().clone());
        let mut transaction = manager
            .begin(TransactionSpec {
                installation_id: run.installation_id.to_owned(),
                instance_id: Some(run.plan.instance_id.to_string()),
                generation: run.plan.generation,
                root: paths.root().to_path_buf(),
            })
            .await?;
        let staging = transaction.staging_dir().to_path_buf();
        self.db()
            .installations()
            .set_staging_path(
                run.installation_id,
                Some(staging.to_string_lossy().as_ref()),
                now_unix(),
            )
            .await?;

        let state_path = transaction.staging_path("state/installation.json")?;
        atomic_write(&state_path, &state_bytes)?;
        let runtime_path = transaction.staging_path("state/runtime.json")?;
        atomic_write(&runtime_path, &runtime_bytes)?;
        transaction.record_step("staging", StepState::Completed, None)?;

        let outcome = match transaction.commit().await {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = transaction.rollback().await;
                return Err(error.into());
            }
        };

        if let Err(error) = self.mark_ready(run.plan, outcome.generation).await {
            tracing::error!(
                instance = %run.plan.instance_id,
                generation = outcome.generation,
                %error,
                "generation is live but the manifest could not be updated; recovery will reconcile"
            );
        }
        if let Err(error) = paths.ensure_state_dir() {
            tracing::warn!(instance = %run.plan.instance_id, %error, "could not create state dir");
        }
        for (path, bytes, label) in [
            (
                paths.installation_state(),
                &state_bytes,
                "installation state",
            ),
            (paths.runtime_state(), &runtime_bytes, "runtime state"),
        ] {
            if let Err(error) = atomic_write(&path, bytes) {
                tracing::warn!(
                    instance = %run.plan.instance_id,
                    label,
                    %error,
                    "could not mirror generation state into the instance"
                );
            }
        }
        self.add_references(run.plan).await;
        self.cleanup_processor_staging(run.plan, run.installation_id)
            .await;

        let bytes = run
            .plan
            .artifacts
            .iter()
            .filter_map(|artifact| artifact.size)
            .fold(0u64, |acc, size| acc.saturating_add(size));
        self.emit(InstallEvent::Committed {
            installation_id: run.installation_id.to_owned(),
            generation: outcome.generation,
            files: outcome.files,
            bytes: outcome.bytes,
        });
        self.publish(DomainEvent::InstallationCompleted {
            context: run.event_context(),
            generation: outcome.generation,
        });
        self.publish(DomainEvent::InstanceReady {
            context: run.event_context(),
            generation: outcome.generation,
        });
        Ok(InstallOutcome {
            installation_id: run.installation_id.to_owned(),
            instance_id: run.plan.instance_id.clone(),
            generation: outcome.generation,
            artifacts: run.plan.artifacts.len(),
            bytes,
            resumed: false,
        })
    }

    fn installed_documents(
        &self,
        plan: &InstallPlan,
        installation_id: &str,
        versions_root: &Path,
    ) -> Result<(Vec<u8>, Vec<u8>), InstallError> {
        let sha = hash_reader(HashAlgorithm::Sha256, plan.profile.raw_json.as_bytes()).map_err(
            |error| {
                InstallError::Storage(Box::new(launcher_storage::StorageError::io(
                    "<profile>",
                    error,
                )))
            },
        )?;
        let profile = ProfileRef {
            id: plan.profile.id.clone(),
            kind: plan.profile.kind,
            loader: plan.profile.loader.clone(),
            source: plan.profile.source.clone(),
            sha256: PlannedHash::new(HashAlgorithm::Sha256, sha)?,
        };
        let logging = plan.logging.as_ref().map(|logging| RuntimeLogging {
            id: logging.id.clone(),
            argument: logging.argument.clone(),
            path: versions_root
                .join(Path::new(&logging.relative_path))
                .to_string_lossy()
                .into_owned(),
            relative_path: logging.relative_path.clone(),
            hash: logging.hash.clone(),
        });
        let bytes = plan
            .artifacts
            .iter()
            .filter_map(|artifact| artifact.size)
            .fold(0u64, |acc, size| acc.saturating_add(size));
        let state = InstalledState {
            schema_version: 1,
            installation_id: installation_id.to_owned(),
            instance_id: plan.instance_id.to_string(),
            generation: plan.generation,
            game: plan.game.clone(),
            loader: plan.loader.clone(),
            runtime: plan.runtime.clone(),
            profile,
            assets_index: plan
                .assets_index
                .as_ref()
                .map(|assets| assets.index_id.clone()),
            assets_layout: plan.assets_index.as_ref().map(|assets| assets.layout),
            logging: logging.clone(),
            artifacts: plan.artifacts.len(),
            bytes,
            committed_at: now_unix(),
        };
        let mut runtime = RuntimeProfile::from_plan(&plan.runtime);
        runtime.logging = logging;
        Ok((pretty_bytes(&state)?, pretty_bytes(&runtime)?))
    }

    async fn mark_ready(&self, plan: &InstallPlan, generation: u64) -> Result<(), InstallError> {
        let paths = self.instances.paths(&plan.instance_id)?;
        let mut manifest = self.instances.get(&plan.instance_id).await?;
        manifest.installation.status = InstanceState::Ready;
        manifest.installation.generation = generation;
        manifest.runtime = plan.runtime.to_spec();
        manifest.updated_at = Some(Timestamp::now());
        manifest.validate().map_err(|source| {
            InstallError::Instance(Box::new(launcher_core::InstanceError::Manifest {
                instance: plan.instance_id.to_string(),
                source,
            }))
        })?;
        let bytes = manifest.to_json_vec().map_err(|source| {
            InstallError::Instance(Box::new(launcher_core::InstanceError::Manifest {
                instance: plan.instance_id.to_string(),
                source,
            }))
        })?;
        atomic_write(paths.manifest(), &bytes)?;
        Ok(())
    }

    async fn add_references(&self, plan: &InstallPlan) {
        let manager = ReferenceManager::new(self.db().clone());
        let owner = ReferenceOwner::instance(&plan.instance_id);
        for artifact in &plan.artifacts {
            let Some(hash) = artifact.primary_hash() else {
                continue;
            };
            let Ok(hash) = hash.to_content_hash() else {
                continue;
            };
            self.add_reference(&manager, &owner, &hash, artifact.role.as_str())
                .await;
        }
        if let Some(assets) = &plan.assets_index {
            for object in &assets.objects {
                let Ok(hash) = object.hash.to_content_hash() else {
                    continue;
                };
                self.add_reference(&manager, &owner, &hash, "asset").await;
            }
        }
    }

    async fn add_reference(
        &self,
        manager: &ReferenceManager,
        owner: &ReferenceOwner,
        hash: &ContentHash,
        purpose: &str,
    ) {
        let record = match self
            .db()
            .artifacts()
            .get_by_hash(hash.algorithm.as_str(), &hash.hex)
            .await
        {
            Ok(Some(record)) => record,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, purpose, "could not look up an artifact for a reference");
                return;
            }
        };
        if let Err(error) = manager.add_reference(&record.id, owner, purpose).await {
            tracing::warn!(%error, purpose, "could not add an artifact reference");
        }
    }

    async fn finish_committed(
        &self,
        installation_id: &str,
        plan: &InstallPlan,
        generation: u64,
    ) -> Result<(), InstallError> {
        self.db()
            .installations()
            .set_state(
                installation_id,
                InstallationState::Committed,
                now_unix(),
                None,
            )
            .await?;
        for step in self
            .db()
            .installation_steps()
            .list_for_installation(installation_id)
            .await?
        {
            if !matches!(
                step.state,
                InstallationStepState::Completed | InstallationStepState::Skipped
            ) {
                self.db()
                    .installation_steps()
                    .set_state(&step.id, InstallationStepState::Completed, now_unix(), None)
                    .await?;
            }
        }
        if let Err(error) = self.mark_ready(plan, generation).await {
            tracing::warn!(%error, "could not reconcile the manifest after recovery");
        }
        self.add_references(plan).await;
        self.cleanup_processor_staging(plan, installation_id).await;
        let paths = self.instances.paths(&plan.instance_id)?;
        let generation_state = paths
            .root()
            .join(".generations")
            .join(generation.to_string())
            .join("state/installation.json");
        if let Ok(bytes) = std::fs::read(&generation_state)
            && let Err(error) = atomic_write(paths.installation_state(), &bytes)
        {
            tracing::warn!(%error, "could not mirror recovered installation state");
        }
        let generation_runtime = paths
            .root()
            .join(".generations")
            .join(generation.to_string())
            .join("state/runtime.json");
        if let Ok(bytes) = std::fs::read(&generation_runtime)
            && let Err(error) = atomic_write(paths.runtime_state(), &bytes)
        {
            tracing::warn!(%error, "could not mirror recovered runtime state");
        }
        let context = EventContext::new(OperationId::new()).with_instance(plan.instance_id.clone());
        self.publish(DomainEvent::InstanceReady {
            context,
            generation,
        });
        Ok(())
    }

    async fn recover_transactions(
        &self,
        instance_id: &InstanceId,
    ) -> Result<Vec<launcher_storage::RecoveryEntry>, InstallError> {
        let paths = self.instances.paths(instance_id)?;
        let manager = TransactionManager::new(self.db().clone());
        let report = manager.recover_root(paths.root()).await?;
        Ok(report.entries)
    }

    async fn begin_step(
        &self,
        run: &RunContext<'_>,
        records: &mut [InstallationStepRecord],
        index: usize,
        step: &InstallStep,
    ) -> Result<(), InstallError> {
        self.set_step_state(&mut records[index], InstallationStepState::Running, None)
            .await?;
        let ordinal = ordinal(index)?;
        self.emit(InstallEvent::StepStarted {
            installation_id: run.installation_id.to_owned(),
            ordinal,
            step: step.name().to_owned(),
            detail: step_detail(step),
        });
        self.publish(DomainEvent::InstallationStepStarted {
            context: run.event_context(),
            step: step.name().to_owned(),
            ordinal,
        });
        Ok(())
    }

    async fn complete_step(
        &self,
        run: &RunContext<'_>,
        records: &mut [InstallationStepRecord],
        index: usize,
        step: &InstallStep,
    ) -> Result<(), InstallError> {
        self.set_step_state(&mut records[index], InstallationStepState::Completed, None)
            .await?;
        self.emit(InstallEvent::StepCompleted {
            installation_id: run.installation_id.to_owned(),
            ordinal: ordinal(index)?,
            step: step.name().to_owned(),
            skipped: false,
        });
        Ok(())
    }

    async fn fail_step(
        &self,
        run: &RunContext<'_>,
        records: &mut [InstallationStepRecord],
        index: usize,
        step: &InstallStep,
        error: &InstallError,
    ) -> Result<(), InstallError> {
        let message = error.to_string();
        self.set_step_state(
            &mut records[index],
            InstallationStepState::Failed,
            Some(message.as_str()),
        )
        .await?;
        self.emit(InstallEvent::StepFailed {
            installation_id: run.installation_id.to_owned(),
            ordinal: ordinal(index)?,
            step: step.name().to_owned(),
            message,
        });
        Ok(())
    }

    async fn set_step_state(
        &self,
        record: &mut InstallationStepRecord,
        state: InstallationStepState,
        error: Option<&str>,
    ) -> Result<(), InstallError> {
        self.db()
            .installation_steps()
            .set_state(&record.id, state, now_unix(), error)
            .await?;
        record.state = state;
        record.error = error.map(str::to_owned);
        Ok(())
    }

    async fn finish_cancelled(
        &self,
        run: &RunContext<'_>,
        records: &mut [InstallationStepRecord],
    ) -> Result<InstallOutcome, InstallError> {
        for record in records.iter_mut() {
            if !matches!(
                record.state,
                InstallationStepState::Completed | InstallationStepState::Skipped
            ) {
                self.set_step_state(record, InstallationStepState::Cancelled, Some("cancelled"))
                    .await?;
            }
        }
        let completed = records
            .iter()
            .filter(|record| {
                matches!(
                    record.state,
                    InstallationStepState::Completed | InstallationStepState::Skipped
                )
            })
            .count();
        let _ = self
            .db()
            .installations()
            .set_state(
                run.installation_id,
                InstallationState::Paused,
                now_unix(),
                Some("cancelled"),
            )
            .await;
        let _ = self
            .drive_instance(&run.plan.instance_id, InstanceState::Cancelled)
            .await;
        self.emit(InstallEvent::Cancelled {
            installation_id: run.installation_id.to_owned(),
            completed_steps: completed,
            total_steps: records.len(),
        });
        Err(InstallError::Cancelled)
    }

    async fn finish_failed(&self, installation_id: &str, plan: &InstallPlan, error: &InstallError) {
        let message = error.to_string();
        let _ = self
            .db()
            .installations()
            .set_state(
                installation_id,
                InstallationState::Failed,
                now_unix(),
                Some(message.as_str()),
            )
            .await;
        let _ = self
            .drive_instance(&plan.instance_id, InstanceState::Failed)
            .await;
        self.emit(InstallEvent::Failed {
            installation_id: installation_id.to_owned(),
            message: message.clone(),
        });
        if let Ok(core) = self.core_installation(installation_id) {
            self.publish(DomainEvent::InstallationFailed {
                context: EventContext::new(OperationId::new())
                    .with_instance(plan.instance_id.clone())
                    .with_installation(core),
                message,
            });
        }
    }

    async fn drive_instance_if_needed(
        &self,
        id: &InstanceId,
        resumed: bool,
    ) -> Result<(), InstallError> {
        let current = self.instances.get(id).await?.installation.status;
        if resumed && current.is_active() {
            return Ok(());
        }
        self.drive_instance(id, InstanceState::Resolving).await?;
        self.drive_instance(id, InstanceState::Downloading).await?;
        Ok(())
    }

    async fn drive_instance(
        &self,
        id: &InstanceId,
        target: InstanceState,
    ) -> Result<(), InstallError> {
        for _ in 0..6 {
            let manifest = self.instances.get(id).await?;
            let current = manifest.installation.status;
            if current == target {
                return Ok(());
            }
            if current.can_transition(target) {
                self.instances.set_state(id, target).await?;
                return Ok(());
            }
            let via = if current == InstanceState::Ready {
                InstanceState::Updating
            } else if current.can_transition(InstanceState::Resolving) {
                InstanceState::Resolving
            } else {
                target
            };
            if via == target {
                break;
            }
            self.instances.set_state(id, via).await?;
        }
        let manifest = self.instances.get(id).await?;
        if manifest.installation.status == target {
            return Ok(());
        }
        Err(InstallError::Instance(Box::new(
            launcher_core::InstanceError::State {
                instance: id.to_string(),
                source: StateTransitionError {
                    from: manifest.installation.status,
                    to: target,
                },
            },
        )))
    }

    async fn verify_file_at(
        &self,
        path: &Path,
        size: Option<u64>,
        hashes: &[PlannedHash],
    ) -> Result<(), InstallError> {
        let path = path.to_path_buf();
        let hashes: Vec<ContentHash> = hashes
            .iter()
            .map(PlannedHash::to_content_hash)
            .collect::<Result<_, _>>()?;
        tokio::task::spawn_blocking(move || verify_blocking(&path, size, &hashes))
            .await
            .map_err(|error| InstallError::request(format!("verify join failed: {error}")))?
    }

    async fn artifact_present(
        &self,
        artifact: &PlannedArtifact,
        path: &Path,
        verify: bool,
    ) -> Result<bool, InstallError> {
        artifact_present_at(path, artifact.size, verify, &artifact.hashes).await
    }

    fn emit(&self, event: InstallEvent) {
        let _ = self.events.send(event);
    }

    fn publish(&self, event: DomainEvent) {
        if let Some(sink) = &self.sink {
            sink.publish(event);
        }
    }

    fn core_installation(&self, value: &str) -> Result<InstallationId, InstallError> {
        InstallationId::parse(value)
            .map_err(|error| InstallError::request(format!("invalid installation id: {error}")))
    }
}

struct Roots {
    libraries: PathBuf,
    assets: PathBuf,
    versions: PathBuf,
    downloads: PathBuf,
    natives: PathBuf,
}

struct RunContext<'a> {
    installation_id: &'a str,
    core_installation: InstallationId,
    operation: OperationId,
    plan: &'a InstallPlan,
    roots: &'a Roots,
    token: &'a CancelToken,
}

impl RunContext<'_> {
    fn event_context(&self) -> EventContext {
        EventContext::new(self.operation)
            .with_instance(self.plan.instance_id.clone())
            .with_installation(self.core_installation)
    }
}

fn outcome_for(
    plan: &InstallPlan,
    installation_id: &str,
    generation: u64,
    resumed: bool,
) -> InstallOutcome {
    let bytes = plan
        .artifacts
        .iter()
        .filter_map(|artifact| artifact.size)
        .fold(0u64, |acc, size| acc.saturating_add(size));
    InstallOutcome {
        installation_id: installation_id.to_owned(),
        instance_id: plan.instance_id.clone(),
        generation,
        artifacts: plan.artifacts.len(),
        bytes,
        resumed,
    }
}

fn scratch_estimate(plan: &InstallPlan) -> u64 {
    let max_artifact = plan
        .artifacts
        .iter()
        .filter_map(|artifact| artifact.size)
        .max()
        .unwrap_or(0);
    let max_asset = plan
        .assets_index
        .as_ref()
        .map(|assets| {
            assets
                .objects
                .iter()
                .map(|object| object.size)
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let total = plan
        .estimated_by_category
        .get(&PlanCategory::Objects)
        .copied()
        .unwrap_or(0);
    let concurrency = u64::from(plan.execution.concurrency.max(1));
    total.min(concurrency.saturating_mul(max_artifact.max(max_asset)))
}

/// Group planned assets by digest, keeping the first-seen order.
///
/// One transfer can serve every logical name that points at the same bytes.
fn group_assets<'a>(objects: &'a [PlannedAssetRef]) -> Vec<Vec<&'a PlannedAssetRef>> {
    let mut slots: HashMap<&'a str, usize> = HashMap::new();
    let mut groups: Vec<Vec<&'a PlannedAssetRef>> = Vec::new();
    for object in objects {
        match slots.get(object.hash.hex.as_str()) {
            Some(&slot) => groups[slot].push(object),
            None => {
                slots.insert(object.hash.hex.as_str(), groups.len());
                groups.push(vec![object]);
            }
        }
    }
    groups
}

fn plan_matches(plan: &InstallPlan, request: &InstallRequest) -> bool {
    if plan.game.version != request.game.version || plan.side != request.side {
        return false;
    }
    if plan.execution.processors != request.options.processors {
        return false;
    }
    let processor_java = request
        .options
        .processor_java
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());
    if plan.execution.processor_java != processor_java {
        return false;
    }
    match (&plan.loader, &request.loader) {
        (None, None) => true,
        (Some(left), Some(right)) => left.id == right.id && left.version == right.version,
        _ => false,
    }
}

fn stage_category(root: &Roots, category: PlanCategory) -> Option<&Path> {
    match category {
        PlanCategory::Libraries => Some(&root.libraries),
        PlanCategory::Assets => Some(&root.assets),
        PlanCategory::Versions => Some(&root.versions),
        PlanCategory::Objects => None,
    }
}

fn final_path(root: &Roots, artifact: &PlannedArtifact) -> Result<PathBuf, InstallError> {
    let category = stage_category(root, artifact.category).ok_or_else(|| {
        InstallError::request(format!(
            "artifact `{}` is not placed in a final category",
            artifact.id
        ))
    })?;
    safe_join(category, Path::new(&artifact.relative_path)).map_err(|error| {
        InstallError::request(format!(
            "artifact path `{}` is unsafe: {error}",
            artifact.relative_path
        ))
    })
}

fn scratch_path(root: &Roots, instance: &InstanceId, label: &str) -> Result<PathBuf, InstallError> {
    let name = launcher_utils::sanitize_file_name(label);
    safe_join(
        &root.downloads,
        Path::new("install")
            .join(instance.as_str())
            .join(format!("{name}.bin")),
    )
    .map_err(|error| InstallError::request(format!("scratch path is unsafe: {error}")))
}

async fn artifact_present_at(
    path: &Path,
    size: Option<u64>,
    verify: bool,
    hashes: &[PlannedHash],
) -> Result<bool, InstallError> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(InstallError::Storage(Box::new(
                launcher_storage::StorageError::io(path, error),
            )));
        }
    };
    if let Some(size) = size
        && metadata.len() != size
    {
        return Ok(false);
    }
    if !verify {
        return Ok(true);
    }
    let path = path.to_path_buf();
    let hashes: Vec<ContentHash> = hashes
        .iter()
        .map(PlannedHash::to_content_hash)
        .collect::<Result<_, _>>()?;
    match tokio::task::spawn_blocking(move || verify_blocking(&path, size, &hashes)).await {
        Ok(Ok(())) => Ok(true),
        Ok(Err(InstallError::Integrity { .. })) => Ok(false),
        Ok(Err(error)) => Err(error),
        Err(error) => Err(InstallError::request(format!(
            "verify join failed: {error}"
        ))),
    }
}

fn verify_blocking(
    path: &Path,
    size: Option<u64>,
    hashes: &[ContentHash],
) -> Result<(), InstallError> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(InstallError::Integrity {
                artifact: path.display().to_string(),
                expected: "present".to_owned(),
                actual: "missing".to_owned(),
            });
        }
        Err(error) => {
            return Err(InstallError::Storage(Box::new(
                launcher_storage::StorageError::io(path, error),
            )));
        }
    };
    if let Some(size) = size
        && metadata.len() != size
    {
        return Err(InstallError::Integrity {
            artifact: path.display().to_string(),
            expected: format!("{size} bytes"),
            actual: format!("{} bytes", metadata.len()),
        });
    }
    for hash in hashes {
        let matched = verify_file(path, hash)?;
        if !matched {
            return Err(InstallError::Integrity {
                artifact: path.display().to_string(),
                expected: hash.to_prefixed_string(),
                actual: "digest differs".to_owned(),
            });
        }
    }
    Ok(())
}

fn profile_directory(plan: &InstallPlan, versions_root: &Path) -> Result<PathBuf, InstallError> {
    let location = match plan.profile.kind {
        ProfileKind::Vanilla => VersionLocation::vanilla(plan.profile.id.as_str())?,
        ProfileKind::Derived => {
            let loader = plan
                .profile
                .loader
                .as_deref()
                .ok_or_else(|| InstallError::request("derived profile has no loader id"))?;
            VersionLocation::derived(loader, plan.profile.id.as_str())?
        }
    };
    Ok(location.directory(versions_root)?)
}

/// Largest single installer entry accepted for extraction into the libraries tree.
const MAX_EMBEDDED_LIBRARY_BYTES: u64 = 256 * 1024 * 1024;

fn extract_embedded_entries(
    installer_path: &Path,
    scratch_root: &Path,
    specs: &[(String, String, Option<u64>)],
) -> Result<Vec<(String, PathBuf)>, InstallError> {
    use std::io::Read;

    let file = std::fs::File::open(installer_path).map_err(|error| {
        InstallError::Storage(Box::new(launcher_storage::StorageError::io(
            installer_path,
            error,
        )))
    })?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| {
        InstallError::Metadata(Box::new(launcher_metadata::MetadataError::Archive {
            document: "installer archive",
            message: error.to_string(),
        }))
    })?;
    std::fs::create_dir_all(scratch_root).map_err(|error| {
        InstallError::Storage(Box::new(launcher_storage::StorageError::io(
            scratch_root,
            error,
        )))
    })?;

    let mut staged = Vec::with_capacity(specs.len());
    for (index, (relative, sha1, size)) in specs.iter().enumerate() {
        let entry_name = format!("maven/{relative}");
        let mut entry = archive
            .by_name(&entry_name)
            .map_err(|_| InstallError::Integrity {
                artifact: relative.clone(),
                expected: format!("`{entry_name}` in the installer"),
                actual: "missing".to_owned(),
            })?;
        if entry.is_symlink() || entry.encrypted() || entry.is_dir() {
            return Err(InstallError::Integrity {
                artifact: relative.clone(),
                expected: "a plain file entry".to_owned(),
                actual: "symlink, encrypted or directory entry".to_owned(),
            });
        }
        if entry.size() > MAX_EMBEDDED_LIBRARY_BYTES {
            return Err(InstallError::Integrity {
                artifact: relative.clone(),
                expected: format!("at most {MAX_EMBEDDED_LIBRARY_BYTES} bytes"),
                actual: format!("{} bytes", entry.size()),
            });
        }
        let mut bytes = Vec::with_capacity(usize::try_from(entry.size()).unwrap_or(0));
        entry
            .by_ref()
            .take(MAX_EMBEDDED_LIBRARY_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| InstallError::Integrity {
                artifact: relative.clone(),
                expected: "readable installer entry".to_owned(),
                actual: error.to_string(),
            })?;
        if bytes.len() as u64 > MAX_EMBEDDED_LIBRARY_BYTES {
            return Err(InstallError::Integrity {
                artifact: relative.clone(),
                expected: format!("at most {MAX_EMBEDDED_LIBRARY_BYTES} bytes"),
                actual: "entry expanded past the limit".to_owned(),
            });
        }
        if let Some(size) = size
            && bytes.len() as u64 != *size
        {
            return Err(InstallError::Integrity {
                artifact: relative.clone(),
                expected: format!("{size} bytes"),
                actual: format!("{} bytes", bytes.len()),
            });
        }
        let actual = hash_reader(HashAlgorithm::Sha1, bytes.as_slice()).map_err(|error| {
            InstallError::Integrity {
                artifact: relative.clone(),
                expected: "a readable installer entry".to_owned(),
                actual: error.to_string(),
            }
        })?;
        if !actual.eq_ignore_ascii_case(sha1) {
            return Err(InstallError::Integrity {
                artifact: relative.clone(),
                expected: format!("sha1:{sha1}"),
                actual: format!("sha1:{actual}"),
            });
        }
        let temp = scratch_root.join(format!("{index}-{sha1}.jar"));
        std::fs::write(&temp, &bytes).map_err(|error| {
            InstallError::Storage(Box::new(launcher_storage::StorageError::io(&temp, error)))
        })?;
        staged.push((relative.clone(), temp));
    }
    Ok(staged)
}

fn ordinal(index: usize) -> Result<u64, InstallError> {
    u64::try_from(index).map_err(|_| InstallError::request("step ordinal is out of range"))
}

fn step_detail(step: &InstallStep) -> Option<String> {
    match step {
        InstallStep::Download { artifact } => Some(artifact.clone()),
        InstallStep::DownloadAssets { index_id } => Some(index_id.clone()),
        InstallStep::ExtractNatives { artifacts } => Some(format!("{} jars", artifacts.len())),
        InstallStep::WriteVersionProfile { profile_id } => Some(profile_id.clone()),
        InstallStep::ExtractInstallerLibraries { libraries } => {
            Some(format!("{} embedded libraries", libraries.len()))
        }
        InstallStep::ApplyProfile { loader } => Some(loader.clone()),
        InstallStep::RunProcessor { processor } => Some(processor.clone()),
        InstallStep::Verify {
            artifacts,
            include_assets,
        } => Some(format!(
            "{} files, assets {include_assets}",
            artifacts.len()
        )),
        InstallStep::Commit { generation } => Some(format!("generation {generation}")),
    }
}

fn step_kind(step: &InstallStep) -> InstallationStepKind {
    match step {
        InstallStep::Download { .. } | InstallStep::DownloadAssets { .. } => {
            InstallationStepKind::Download
        }
        InstallStep::ExtractNatives { .. } => InstallationStepKind::Extract,
        InstallStep::ExtractInstallerLibraries { .. } => InstallationStepKind::Extract,
        InstallStep::WriteVersionProfile { .. } | InstallStep::ApplyProfile { .. } => {
            InstallationStepKind::ApplyProfile
        }
        InstallStep::RunProcessor { .. } => InstallationStepKind::RunProcessor,
        InstallStep::Verify { .. } => InstallationStepKind::Verify,
        InstallStep::Commit { .. } => InstallationStepKind::Commit,
    }
}

fn pretty_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, InstallError> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| InstallError::request(format!("state serialization failed: {error}")))?;
    bytes.push(b'\n');
    Ok(bytes)
}
