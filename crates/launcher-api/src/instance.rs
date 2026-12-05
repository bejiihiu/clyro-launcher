//! Instance, installation, launch and process commands.
//!
//! These methods are thin over `launcher-core`, `launcher-install` and
//! `launcher-launch`, with two facade-only responsibilities: turning a long install
//! into a background task that reports its attempt id immediately, and translating
//! a stored flattened version profile back into resolver inputs for launch.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use launcher_core::{
    GameChannel, GameSpec, InstanceId, InstanceManifest, InstanceMetadataUpdate, InstanceSettings,
    InstanceState, InstanceStatus, InstanceSummary, LoaderId, LoaderSpec, MemorySpec, RuntimeSpec,
    ValidationReport, WindowSettings,
};
use launcher_db::{InstallationRecord, InstallationState as DbInstallationState, RuntimeSource};
use launcher_diagnostics::integrity::{
    CancellationToken as DiagnosticsCancellationToken, RepairReport, RepairRequest, RepairTarget,
};
use launcher_install::{
    CancelToken, GameRef, InstallOptions, InstallPlan, InstallRequest, InstallSide, InstalledState,
    LoaderRequest, PlanCategory, ProcessorConsent, ProfileKind, RuntimePreference,
};
use launcher_launch::{
    GcProfile, LaunchOverrides, LaunchPaths, LaunchPlanBuilder, ProcessId, ProcessRecord,
    default_client_jar,
};
use launcher_metadata::{ProfileLibrary, VersionJson};
use launcher_resolver::{
    LibrarySource, MergedVersion, ResolveContext, ResolveRequest, resolve_version,
};
use launcher_runtime::{
    JavaRuntime, RuntimeRequirement, RuntimeStrategy as RuntimeSelectionStrategy, host_arch,
    host_os, resolve_java_executable,
};
use launcher_storage::{StorageCategory, StorageManager, VersionLocation, versions};
use launcher_utils::{OperationId, now_unix};
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ApiErrorCode};
use crate::events::{DiagnosticLevel, LauncherEvent, MaintenancePhase};
use crate::launcher::Launcher;

/// Request to create a fresh instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateInstanceRequest {
    /// Stable id and directory name.
    pub id: String,
    /// User-visible name.
    pub name: String,
    /// Minecraft version.
    pub game_version: String,
    /// Release channel.
    #[serde(default)]
    pub game_channel: GameChannel,
    /// Loader selection.
    pub loader: LoaderSpec,
    /// Java selection.
    pub runtime: RuntimeSpec,
    /// Memory limits.
    pub memory: MemorySpec,
    /// Game directory relative to the instance root.
    pub game_directory: String,
}

impl CreateInstanceRequest {
    /// Vanilla release instance with default runtime and memory.
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        game_version: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            game_version: game_version.into(),
            game_channel: GameChannel::Release,
            loader: LoaderSpec::vanilla(),
            runtime: RuntimeSpec::default(),
            memory: MemorySpec::default(),
            game_directory: launcher_core::GAME_DIR.to_owned(),
        }
    }

    /// Use a specific loader and version.
    #[must_use]
    pub fn with_loader(mut self, loader: LoaderSpec) -> Self {
        self.loader = loader;
        self
    }

    /// Override memory.
    #[must_use]
    pub const fn with_memory(mut self, memory: MemorySpec) -> Self {
        self.memory = memory;
        self
    }
}

/// Fields that can be updated after creation. The id never changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInstanceRequest {
    /// Instance to update.
    pub id: String,
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New game version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_version: Option<String>,
    /// New game channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_channel: Option<GameChannel>,
    /// New loader.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderSpec>,
    /// New runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeSpec>,
    /// New memory limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemorySpec>,
}

/// Journal state of an installation attempt, as the UI sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallationStage {
    /// The engine is executing the plan right now.
    Running,
    /// Stopped at a safe point and can continue.
    Paused,
    /// Staging was committed and the instance is ready.
    Committed,
    /// Staging was thrown away.
    RolledBack,
    /// Unrecoverable failure.
    Failed,
    /// Cancelled by the user.
    Cancelled,
}

impl InstallationStage {
    /// Whether a stored plan can still be resumed from this stage.
    pub const fn is_resumable(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Paused | Self::Failed | Self::Cancelled
        )
    }

    /// Stable text form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Committed => "committed",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn from_db(state: DbInstallationState) -> Self {
        match state {
            DbInstallationState::Running => Self::Running,
            DbInstallationState::Paused => Self::Paused,
            DbInstallationState::Committed => Self::Committed,
            DbInstallationState::RolledBack => Self::RolledBack,
            DbInstallationState::Failed => Self::Failed,
            DbInstallationState::Cancelled => Self::Cancelled,
        }
    }
}

/// One installation attempt from the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallationInfo {
    /// Opaque attempt id accepted by [`Launcher::resume_installation`].
    pub id: String,
    /// Instance being built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Adapter/plan kind (`vanilla`, `fabric`, `forge`, `pack`, ...).
    pub kind: String,
    /// Minecraft version the plan targets.
    pub game_version: String,
    /// Loader id, when the plan uses one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader_id: Option<String>,
    /// Loader version, when the plan uses one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader_version: Option<String>,
    /// Journal state.
    pub state: InstallationStage,
    /// Generation this attempt produces.
    pub generation: i64,
    /// Last failure message, already scrubbed by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Unix seconds when the attempt was created.
    pub created_at: i64,
    /// Unix seconds of the last update.
    pub updated_at: i64,
}

impl InstallationInfo {
    fn from_record(record: InstallationRecord) -> Self {
        Self {
            id: record.id,
            instance_id: record.instance_id,
            kind: record.kind,
            game_version: record.game_version,
            loader_id: record.loader_id,
            loader_version: record.loader_version,
            state: InstallationStage::from_db(record.state),
            generation: record.generation,
            error: record.error,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }

    /// Whether [`Launcher::resume_installation`] can continue this attempt.
    pub const fn is_resumable(&self) -> bool {
        self.state.is_resumable()
    }
}

/// Clone one instance into another id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloneInstanceRequest {
    /// Source instance.
    pub source: String,
    /// New id.
    pub target: String,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Move one instance to a new id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveInstanceRequest {
    /// Current id.
    pub id: String,
    /// New id.
    pub new_id: String,
}

/// Explicit confirmation for a destructive command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Confirm {
    /// Id the UI believes it is acting on.
    pub expected_id: String,
    /// Allow the command even when the instance is active.
    pub force: bool,
}

impl Confirm {
    /// Build a confirmation for one id.
    pub fn new(expected_id: impl Into<String>) -> Self {
        Self {
            expected_id: expected_id.into(),
            force: false,
        }
    }

    /// Allow a forced action.
    #[must_use]
    pub const fn force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    pub(crate) fn check(&self, id: &InstanceId) -> Result<(), ApiError> {
        if self.expected_id != id.as_str() {
            return Err(ApiError::invalid(format!(
                "confirmation expected `{}`, command targets `{id}`",
                self.expected_id
            )));
        }
        Ok(())
    }
}

/// Optional launch overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOptions {
    /// Per-launch memory override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemorySpec>,
    /// Window override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowSettings>,
    /// Extra JVM arguments, one argv entry each.
    #[serde(default)]
    pub user_jvm_args: Vec<String>,
    /// GC profile name. Not part of the serialized UI DTO yet.
    #[serde(skip)]
    pub gc: GcProfile,
    /// Window resolution override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<(u32, u32)>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            memory: None,
            window: None,
            user_jvm_args: Vec::new(),
            gc: GcProfile::Default,
            resolution: None,
        }
    }
}

/// One captured game log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessLogLine {
    /// `stdout` or `stderr`.
    pub stream: String,
    /// Redacted text.
    pub text: String,
    /// Unix seconds when captured.
    pub at: i64,
}

impl Launcher {
    /// Create an instance directory and index row.
    pub async fn create_instance(
        &self,
        request: CreateInstanceRequest,
    ) -> Result<InstanceId, ApiError> {
        let id = InstanceId::parse(&request.id)?;
        let core = launcher_core::CreateInstanceRequest {
            id: id.clone(),
            name: request.name,
            game: GameSpec {
                version: request.game_version,
                channel: request.game_channel,
            },
            loader: request.loader,
            runtime: request.runtime,
            memory: request.memory,
            game_directory: request.game_directory,
        };
        self.inner.instances.create(core).await?;
        Ok(id)
    }

    /// List every indexed instance.
    pub async fn list_instances(&self) -> Result<Vec<InstanceSummary>, ApiError> {
        Ok(self.inner.instances.list().await?)
    }

    /// Read one manifest.
    pub async fn instance(&self, id: &InstanceId) -> Result<InstanceManifest, ApiError> {
        Ok(self.inner.instances.get(id).await?)
    }

    /// Newest installation attempt in the journal, if the instance ever ran one.
    ///
    /// The resume flow needs the attempt id, which the manifest does not carry.
    pub async fn latest_installation(
        &self,
        id: &InstanceId,
    ) -> Result<Option<InstallationInfo>, ApiError> {
        Ok(self
            .inner
            .db
            .installations()
            .latest_for_instance(id.as_str())
            .await?
            .map(InstallationInfo::from_record))
    }

    /// One attempt by id.
    pub async fn installation(
        &self,
        installation_id: &str,
    ) -> Result<Option<InstallationInfo>, ApiError> {
        Ok(self
            .inner
            .db
            .installations()
            .get(installation_id)
            .await?
            .map(InstallationInfo::from_record))
    }

    /// Per-instance heap override, or `None` when the manifest value applies.
    pub async fn instance_memory(&self, id: &InstanceId) -> Result<Option<MemorySpec>, ApiError> {
        let settings = InstanceSettings::load(&self.inner.db, id).await?;
        Ok(settings.memory)
    }

    /// Persist the per-instance heap override used by launches.
    pub async fn set_instance_memory(
        &self,
        id: &InstanceId,
        memory: MemorySpec,
    ) -> Result<(), ApiError> {
        let mut settings = InstanceSettings::load(&self.inner.db, id).await?;
        settings.memory = Some(memory);
        settings.save(&self.inner.db, id).await?;
        Ok(())
    }

    /// Update mutable metadata.
    pub async fn update_instance(
        &self,
        request: UpdateInstanceRequest,
    ) -> Result<InstanceManifest, ApiError> {
        let id = InstanceId::parse(&request.id)?;
        let current = self.inner.instances.get(&id).await?;
        let game = match (request.game_version, request.game_channel) {
            (None, None) => None,
            (version, channel) => Some(GameSpec {
                version: version.unwrap_or(current.game.version),
                channel: channel.unwrap_or(current.game.channel),
            }),
        };
        let update = InstanceMetadataUpdate {
            name: request.name,
            game,
            loader: request.loader,
            runtime: request.runtime,
            memory: request.memory,
        };
        Ok(self.inner.instances.update_metadata(&id, update).await?)
    }

    /// Rename without touching the id or directory.
    pub async fn rename_instance(
        &self,
        id: &InstanceId,
        name: impl Into<String>,
    ) -> Result<InstanceManifest, ApiError> {
        Ok(self.inner.instances.rename(id, name).await?)
    }

    /// Clone an instance.
    pub async fn clone_instance(
        &self,
        request: CloneInstanceRequest,
    ) -> Result<InstanceId, ApiError> {
        let source = InstanceId::parse(&request.source)?;
        let target = InstanceId::parse(&request.target)?;
        self.inner
            .instances
            .clone_instance(&source, target.clone(), request.name)
            .await?;
        Ok(target)
    }

    /// Move an instance to another id.
    pub async fn move_instance(
        &self,
        request: MoveInstanceRequest,
    ) -> Result<InstanceManifest, ApiError> {
        let id = InstanceId::parse(&request.id)?;
        let new_id = InstanceId::parse(&request.new_id)?;
        Ok(self.inner.instances.move_instance(&id, new_id).await?)
    }

    /// Delete an instance after explicit confirmation.
    pub async fn delete_instance(
        &self,
        id: &InstanceId,
        confirm: &Confirm,
    ) -> Result<bool, ApiError> {
        confirm.check(id)?;
        if !confirm.force {
            let status = self.inner.instances.status(id).await?;
            if status.active {
                return Err(ApiError::new(
                    ApiErrorCode::Busy,
                    "instance is busy; stop it or confirm a forced delete",
                ));
            }
        }
        Ok(self.inner.instances.delete(id).await?)
    }

    /// Apply one checked lifecycle transition.
    ///
    /// Normal install/launch flows drive their own states; this is for recovery and
    /// import flows that need to reconcile a manifest with the engine's state machine.
    /// Invalid transitions are rejected by `launcher-core`.
    pub async fn set_instance_state(
        &self,
        id: &InstanceId,
        next: InstanceState,
    ) -> Result<InstanceManifest, ApiError> {
        Ok(self.inner.instances.set_state(id, next).await?)
    }

    /// Structural validation.
    pub async fn validate_instance(&self, id: &InstanceId) -> Result<ValidationReport, ApiError> {
        Ok(self.inner.instances.validate(id).await?)
    }

    /// Compact status.
    pub async fn instance_status(&self, id: &InstanceId) -> Result<InstanceStatus, ApiError> {
        Ok(self.inner.instances.status(id).await?)
    }

    /// Start an install and return as soon as the attempt id exists.
    ///
    /// The rest of the work continues in the background; progress arrives on the
    /// facade event stream and failures are published as typed error events.
    pub async fn install(
        &self,
        request: InstallRequest,
    ) -> Result<launcher_core::InstallationId, ApiError> {
        self.start_install(request).await
    }

    /// Re-run the pinned game/loader plan for an instance.
    ///
    /// A ready instance moves to `Updating` first. A failed/cancelled/incomplete one
    /// is handed to the engine's resume path, which reuses the stored plan when it
    /// still matches. `processors` is the caller's explicit Forge/NeoForge consent;
    /// the facade never turns it on by itself.
    pub async fn update_installation(
        &self,
        id: &InstanceId,
        processors: ProcessorConsent,
    ) -> Result<launcher_core::InstallationId, ApiError> {
        let manifest = self.inner.instances.get(id).await?;
        let status = manifest.installation.status;
        if status.is_active() {
            return Err(ApiError::new(
                ApiErrorCode::Busy,
                format!("instance `{id}` is `{}`", status.as_str()),
            ));
        }
        if !matches!(
            status,
            InstanceState::Ready
                | InstanceState::Failed
                | InstanceState::Cancelled
                | InstanceState::Incomplete
                | InstanceState::Created
        ) {
            return Err(ApiError::new(
                ApiErrorCode::InstanceNotReady,
                format!(
                    "instance `{id}` cannot be updated from `{}`",
                    status.as_str()
                ),
            ));
        }
        if status == InstanceState::Ready {
            self.inner
                .instances
                .set_state(id, InstanceState::Updating)
                .await?;
        }
        let loader = match &manifest.loader.id {
            LoaderId::Vanilla => None,
            loader => Some(LoaderRequest {
                id: loader.clone(),
                version: manifest.loader.version.clone().ok_or_else(|| {
                    ApiError::invalid(format!(
                        "loader `{}` has no pinned version to reinstall",
                        loader.as_str()
                    ))
                })?,
            }),
        };
        let mut options = InstallOptions {
            processors,
            ..InstallOptions::default()
        };
        if options.processors.enabled {
            let requirement = RuntimeRequirement::new(
                u32::from(manifest.runtime.java_major),
                host_os(),
                host_arch(),
            );
            let selection = self.inner.runtimes.select_for(&requirement).await?;
            options.processor_java = Some(resolve_java_executable(&selection.runtime.home)?);
        }
        let request = InstallRequest {
            instance_id: id.clone(),
            game: GameRef {
                version: manifest.game.version.clone(),
                channel: manifest.game.channel,
            },
            loader,
            side: InstallSide::Client,
            options,
            java: RuntimePreference::Auto,
        };
        let result = self.start_install(request).await;
        if result.is_err() {
            // a compile-time failure never reaches the engine's own failure path
            if self
                .inner
                .instances
                .get(id)
                .await
                .is_ok_and(|current| current.installation.status == InstanceState::Updating)
            {
                let _ = self
                    .inner
                    .instances
                    .set_state(id, InstanceState::Failed)
                    .await;
            }
        }
        result
    }

    async fn start_install(
        &self,
        request: InstallRequest,
    ) -> Result<launcher_core::InstallationId, ApiError> {
        if self.inner.config.network.offline {
            return Err(ApiError::new(
                ApiErrorCode::Offline,
                "installing requires network access",
            ));
        }
        request.validate()?;
        let instance = request.instance_id.clone();
        let operation = OperationId::new();
        self.inner.operations.begin_install(&instance, operation);

        let mut events = self.inner.install.subscribe();
        let token = CancelToken::new();
        let (sender, receiver) =
            tokio::sync::oneshot::channel::<Result<launcher_core::InstallationId, ApiError>>();
        let launcher = self.clone();
        let instance_key = instance.clone();
        let handle = tokio::spawn(async move {
            let mut future = Box::pin(
                launcher
                    .inner
                    .install
                    .install_cancellable(request, token.clone()),
            );
            let mut announced: Option<String> = None;
            let mut sender = Some(sender);
            loop {
                tokio::select! {
                    event = events.recv() => {
                        match event {
                            Ok(launcher_install::InstallEvent::Started { installation_id, .. }) => {
                                launcher.inner.operations.bind_installation(&installation_id, operation);
                                launcher
                                    .inner
                                    .install_cancellations
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .insert(installation_id.clone(), token.clone());
                                announced = Some(installation_id.clone());
                                if let Some(sender) = sender.take() {
                                    let parsed = launcher_core::InstallationId::parse(&installation_id)
                                        .map_err(ApiError::from);
                                    let _ = sender.send(parsed);
                                }
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                        }
                    }
                    result = &mut future => {
                        if let Err(error) = result {
                            let api = ApiError::from(error);
                            if let Some(sender) = sender.take() {
                                let _ = sender.send(Err(api.clone()));
                            }
                            launcher.emit_error(operation, &api);
                        }
                        break;
                    }
                }
            }
            launcher
                .inner
                .operations
                .finish_pending_install(&instance_key);
            if let Some(installation) = announced {
                launcher
                    .inner
                    .install_cancellations
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&installation);
            }
        });
        crate::launcher::push_task(Arc::clone(&self.inner), handle);

        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(ApiError::internal(
                "install task ended before announcing an installation id",
            )),
        }
    }

    /// Ask a running attempt to cancel at the next safe point.
    pub async fn cancel_installation(&self, id: &str) -> Result<(), ApiError> {
        let token = self
            .inner
            .install_cancellations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("installation `{id}` is not running")))?;
        token.cancel();
        Ok(())
    }

    /// Resume a paused or interrupted attempt.
    pub async fn resume_installation(&self, id: &str) -> Result<(), ApiError> {
        if self.inner.config.network.offline {
            return Err(ApiError::new(
                ApiErrorCode::Offline,
                "resuming an installation requires network access",
            ));
        }
        let installation = launcher_core::InstallationId::parse(id)?;
        let key = installation.to_string();
        if self.inner.db.installations().get(&key).await?.is_none() {
            return Err(ApiError::not_found(format!("installation `{id}`")));
        }
        let operation = OperationId::new();
        self.inner.operations.bind_installation(&key, operation);
        let token = CancelToken::new();
        self.inner
            .install_cancellations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key.clone(), token.clone());

        let launcher = self.clone();
        let handle = tokio::spawn(async move {
            if let Err(error) = launcher.inner.install.resume_cancellable(&key, token).await {
                let api = ApiError::from(error);
                launcher.emit_error(operation, &api);
            }
            launcher
                .inner
                .install_cancellations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&key);
        });
        crate::launcher::push_task(Arc::clone(&self.inner), handle);
        Ok(())
    }

    /// Scan and repair one instance.
    ///
    /// Equivalent to [`Launcher::repair_instance_cancellable`] with no token.
    pub async fn repair_instance(&self, id: &InstanceId) -> Result<RepairReport, ApiError> {
        self.repair_instance_cancellable(id, None).await
    }

    /// Scan and repair one instance, stopping between files when cancelled.
    ///
    /// Every repaired file is committed atomically, so a cancelled run leaves the
    /// already-repaired files in place and returns [`ApiErrorCode::Cancelled`] instead
    /// of pretending the whole instance was verified.
    pub async fn repair_instance_cancellable(
        &self,
        id: &InstanceId,
        cancel: Option<CancelToken>,
    ) -> Result<RepairReport, ApiError> {
        let operation = OperationId::new();
        let targets = self.repair_targets(id).await?;
        let cancellation = DiagnosticsCancellationToken::new();
        let bridge = match cancel {
            Some(token) => {
                if token.is_cancelled() {
                    cancellation.cancel();
                    None
                } else {
                    let cancellation = cancellation.clone();
                    Some(tokio::spawn(async move {
                        token.cancelled().await;
                        cancellation.cancel();
                    }))
                }
            }
            None => None,
        };
        let request = RepairRequest::new(id.clone())
            .with_targets(targets)
            .with_cancellation(cancellation);
        let launcher = self.clone();
        let request = request.with_progress(std::sync::Arc::new(move |progress| {
            launcher.emit(LauncherEvent::Maintenance {
                operation,
                phase: MaintenancePhase::Progress,
                done: progress.done as u64,
                total: progress.total as u64,
                detail: Some(format!("{:?}", progress.phase).to_ascii_lowercase()),
            });
        }));
        self.emit(LauncherEvent::Maintenance {
            operation,
            phase: MaintenancePhase::Started,
            done: 0,
            total: 0,
            detail: Some("integrity".to_owned()),
        });
        let result = self.inner.integrity.repair(request).await;
        if let Some(bridge) = bridge {
            bridge.abort();
        }
        match result {
            Ok(report) if report.cancelled => {
                let api = ApiError::new(ApiErrorCode::Cancelled, "integrity repair cancelled");
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Failed,
                    done: report.repaired as u64,
                    total: report.planned as u64,
                    detail: Some("integrity repair cancelled".to_owned()),
                });
                Err(api)
            }
            Ok(report) => {
                self.emit(LauncherEvent::Maintenance {
                    operation,
                    phase: MaintenancePhase::Finished,
                    done: report.repaired as u64,
                    total: report.planned as u64,
                    detail: Some("integrity".to_owned()),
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

    async fn repair_targets(&self, id: &InstanceId) -> Result<Vec<RepairTarget>, ApiError> {
        let mut targets = Vec::new();
        let Some(record) = self
            .inner
            .db
            .installations()
            .latest_for_instance(id.as_str())
            .await?
        else {
            return Ok(targets);
        };
        let Some(json) = record.plan_json.as_deref() else {
            return Ok(targets);
        };
        let Ok(plan) = InstallPlan::from_json(json) else {
            self.emit(LauncherEvent::Diagnostics {
                operation: OperationId::new(),
                level: DiagnosticLevel::Warning,
                message: "stored install plan is unreadable; repair will only refresh references"
                    .to_owned(),
            });
            return Ok(targets);
        };
        for artifact in &plan.artifacts {
            let Some(hash) = artifact.primary_hash() else {
                continue;
            };
            let Ok(hash) = hash.to_content_hash() else {
                continue;
            };
            let target = match artifact.category {
                PlanCategory::Libraries => Some(
                    RepairTarget::new(
                        artifact.id.clone(),
                        StorageCategory::Libraries,
                        artifact.relative_path.clone(),
                        hash,
                        artifact.url.clone(),
                    )
                    .with_size(artifact.size.unwrap_or(0))
                    .with_reference_purpose("library"),
                ),
                PlanCategory::Assets => Some(
                    RepairTarget::new(
                        artifact.id.clone(),
                        StorageCategory::Assets,
                        artifact.relative_path.clone(),
                        hash,
                        artifact.url.clone(),
                    )
                    .with_size(artifact.size.unwrap_or(0))
                    .with_reference_purpose("asset"),
                ),
                _ => None,
            };
            if let Some(target) = target {
                targets.push(target);
            }
        }
        if let Some(assets) = &plan.assets_index {
            for object in &assets.objects {
                let Ok(hash) = object.hash.to_content_hash() else {
                    continue;
                };
                targets.push(
                    RepairTarget::new(
                        object.logical.clone(),
                        StorageCategory::Assets,
                        object.relative_path.clone(),
                        hash,
                        object.url.clone(),
                    )
                    .with_size(object.size)
                    .with_reference_purpose("asset"),
                );
            }
        }
        Ok(targets)
    }

    /// Build and spawn a launch.
    pub async fn launch(
        &self,
        id: &InstanceId,
        options: LaunchOptions,
    ) -> Result<ProcessId, ApiError> {
        let manifest = self.inner.instances.get(id).await?;
        if manifest.installation.status != InstanceState::Ready {
            return Err(ApiError::new(
                ApiErrorCode::InstanceNotReady,
                format!(
                    "instance `{id}` is `{}`, not ready",
                    manifest.installation.status.as_str()
                ),
            ));
        }
        let paths = self.inner.instances.paths(id)?;
        let installed: InstalledState = {
            let bytes = std::fs::read(paths.installation_state()).map_err(|error| {
                ApiError::new(
                    ApiErrorCode::Integrity,
                    format!("read installation state: {error}"),
                )
            })?;
            serde_json::from_slice(&bytes)?
        };
        let versions_root = self
            .inner
            .storage
            .category_root(StorageCategory::Versions)
            .await?;
        let location = match installed.profile.kind {
            ProfileKind::Vanilla => VersionLocation::vanilla(installed.profile.id.clone())?,
            ProfileKind::Derived => {
                let loader = installed
                    .profile
                    .loader
                    .as_deref()
                    .ok_or_else(|| ApiError::integrity("derived profile has no loader id"))?;
                VersionLocation::derived(loader, installed.profile.id.clone())?
            }
        };
        let stored = versions::load(&versions_root, &location)?;
        let text = String::from_utf8(stored.raw)
            .map_err(|error| ApiError::integrity(format!("profile is not UTF-8: {error}")))?;
        let version_json = VersionJson::parse(&text)?;
        let mut merged = resolve_version(&version_json, None, |_| None)?;
        restore_loader_libraries(&mut merged);

        let dependencies = self
            .inner
            .resolver
            .resolve(&ResolveRequest::new(&merged, ResolveContext::current()))?;
        if dependencies.is_blocked() {
            let message = dependencies
                .conflicts
                .with_severity(launcher_resolver::ConflictSeverity::Error)
                .next()
                .map(|conflict| conflict.to_string())
                .unwrap_or_else(|| "dependency resolution has blocking conflicts".to_owned());
            return Err(ApiError::new(ApiErrorCode::Integrity, message));
        }

        let required = launcher_launch::required_java_major(&manifest, &merged);
        let java = self.select_runtime(&manifest, required).await?;

        let mut settings = InstanceSettings::load(&self.inner.db, id).await?;
        if let Some(memory) = options.memory {
            settings.memory = Some(memory);
        }
        if let Some(window) = options.window {
            settings.window = window;
        }

        let auth = self.active_launch_auth().await?;
        let libraries_root = self
            .inner
            .storage
            .category_root(StorageCategory::Libraries)
            .await?;
        let assets_root = self
            .inner
            .storage
            .category_root(StorageCategory::Assets)
            .await?;
        let natives_root = self
            .inner
            .storage
            .category_root(StorageCategory::Natives)
            .await?;
        let log_dir = paths.logs_dir();
        let client_jar = default_client_jar(&versions_root, &location)?;
        let logging_config = installed
            .logging
            .as_ref()
            .map(|logging| PathBuf::from(&logging.path));
        let launch_paths = LaunchPaths {
            instance_root: paths.root().to_path_buf(),
            libraries_root,
            assets_root,
            natives_root,
            log_dir,
            client_jar,
            logging_config,
        };

        let overrides = LaunchOverrides {
            user_jvm_args: options.user_jvm_args,
            gc: options.gc,
            resolution: options.resolution,
            ..LaunchOverrides::default()
        };
        let plan = LaunchPlanBuilder::new(
            manifest,
            merged,
            dependencies,
            java,
            settings,
            auth,
            launch_paths,
        )
        .with_overrides(overrides)
        .build_async()
        .await?;

        let operation = OperationId::new();
        self.inner.operations.begin_process(id, operation);
        match self.inner.processes.spawn(&plan).await {
            Ok(process) => {
                self.inner.operations.bind_process(id, &process.to_string());
                self.emit(LauncherEvent::Diagnostics {
                    operation,
                    level: DiagnosticLevel::Info,
                    message: format!("launched instance `{id}`"),
                });
                Ok(process)
            }
            Err(error) => {
                self.inner.operations.finish_pending_process(id);
                Err(ApiError::from(error))
            }
        }
    }

    async fn select_runtime(
        &self,
        manifest: &InstanceManifest,
        required: u32,
    ) -> Result<JavaRuntime, ApiError> {
        if manifest.runtime.strategy == launcher_core::RuntimeStrategy::Custom {
            let path = manifest.runtime.custom_path.as_deref().ok_or_else(|| {
                ApiError::new(ApiErrorCode::JavaMissing, "custom runtime has no path")
            })?;
            let executable = PathBuf::from(path);
            if !executable.is_file() {
                return Err(ApiError::new(
                    ApiErrorCode::JavaMissing,
                    format!("custom Java executable `{path}` does not exist"),
                ));
            }
            let home = executable
                .parent()
                .and_then(Path::parent)
                .unwrap_or_else(|| executable.parent().unwrap_or(Path::new("")))
                .to_path_buf();
            return Ok(JavaRuntime {
                path: executable,
                home,
                major: u32::from(manifest.runtime.java_major),
                full_version: format!("custom-{}", manifest.runtime.java_major),
                vendor: "custom".to_owned(),
                arch: host_arch(),
                os: host_os(),
                source: RuntimeSource::Custom,
                installed_at: now_unix(),
            });
        }

        let strategy = match manifest.runtime.strategy {
            launcher_core::RuntimeStrategy::Managed => RuntimeSelectionStrategy::Managed,
            launcher_core::RuntimeStrategy::System => RuntimeSelectionStrategy::System,
            launcher_core::RuntimeStrategy::Custom => RuntimeSelectionStrategy::Custom,
        };
        let requirement =
            RuntimeRequirement::new(required, host_os(), host_arch()).with_strategy(strategy);
        let selection = self.inner.runtimes.select_for(&requirement).await?;
        resolve_java_executable(&selection.runtime.home)?;
        Ok(selection.runtime)
    }

    /// Stop a process gracefully.
    pub async fn stop_process(&self, id: ProcessId) -> Result<(), ApiError> {
        self.inner.processes.stop(id).await?;
        Ok(())
    }

    /// Force-kill a process.
    pub async fn kill_process(&self, id: ProcessId) -> Result<(), ApiError> {
        self.inner.processes.kill(id).await?;
        Ok(())
    }

    /// Every process this launcher session knows.
    pub fn processes(&self) -> Vec<ProcessRecord> {
        self.inner.processes.records()
    }

    /// Captured output for one process, newest `tail` lines.
    pub fn process_logs(&self, id: ProcessId, tail: usize) -> Vec<ProcessLogLine> {
        let Some(lines) = self.inner.processes.output(id) else {
            return Vec::new();
        };
        let start = lines.len().saturating_sub(tail);
        lines[start..]
            .iter()
            .map(|line| ProcessLogLine {
                stream: line.stream.as_str().to_owned(),
                text: line.text.clone(),
                at: line.at,
            })
            .collect()
    }

    /// Open the instance directory with the OS handler.
    pub async fn open_instance_folder(&self, id: &InstanceId) -> Result<(), ApiError> {
        let path = self.inner.instances.paths(id)?.root().to_path_buf();
        open_path(&path)
    }

    /// Open the game directory with the OS handler.
    pub async fn open_game_folder(&self, id: &InstanceId) -> Result<(), ApiError> {
        let manifest = self.inner.instances.get(id).await?;
        let path = self
            .inner
            .instances
            .paths(id)?
            .game_dir_for(&manifest.paths.game_directory)?;
        open_path(&path)
    }

    /// Open the game log directory with the OS handler.
    pub async fn open_logs(&self, id: &InstanceId) -> Result<(), ApiError> {
        let path = self.inner.instances.paths(id)?.logs_dir();
        open_path(&path)
    }

    /// Open an http(s) URL with the OS handler.
    pub fn open_url(&self, url: &str) -> Result<(), ApiError> {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            return Err(ApiError::invalid("only http and https URLs can be opened"));
        }
        if url.chars().any(char::is_control) {
            return Err(ApiError::invalid("URL contains a control character"));
        }
        open::that(url).map_err(|error| {
            ApiError::new(ApiErrorCode::Storage, format!("open URL failed: {error}"))
        })
    }

    /// Requirement guard used by network commands.
    pub(crate) fn require_online(&self) -> Result<(), ApiError> {
        if self.inner.config.network.offline {
            return Err(ApiError::new(
                ApiErrorCode::Offline,
                "the launcher is in offline mode",
            ));
        }
        Ok(())
    }
}

pub(crate) fn open_path(path: &Path) -> Result<(), ApiError> {
    open::that(path).map_err(|error| {
        ApiError::new(
            ApiErrorCode::Storage,
            format!("open {} failed: {error}", path.display()),
        )
    })
}

/// The stored profile is flat: the installer turns every loader library into a
/// `libraries[]` entry with a Maven base `url`, because a flat document cannot keep a
/// separate `LibrarySource::Loader` list. The resolver needs that distinction to apply
/// its sidecar rules, so this maps base-url-only entries back to loader libraries.
fn restore_loader_libraries(merged: &mut MergedVersion) {
    for library in &mut merged.libraries {
        let LibrarySource::Mojang(entry) = library else {
            continue;
        };
        if entry.downloads.artifact.is_some() {
            continue;
        }
        let Some(url) = entry.url.as_deref().filter(|url| !url.trim().is_empty()) else {
            continue;
        };
        *library = LibrarySource::Loader(ProfileLibrary {
            name: entry.name.clone(),
            url: url.to_owned(),
            md5: None,
            sha1: None,
            sha256: None,
            sha512: None,
            size: None,
        });
    }
}
