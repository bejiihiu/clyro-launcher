//! the one bridge between the gpui thread and `launcher-api`.
//!
//! `LauncherClient` owns a dedicated multi-thread tokio runtime and exactly one
//! `Launcher`. every command runs inside that runtime (the facade spawns its own
//! tasks from there, which panics outside a runtime context) and the ui awaits the
//! `JoinHandle`. `LauncherEvent`s are forwarded by one background task into a
//! bounded mpsc so a slow ui can never grow an unbounded queue.
//!
//! keeping this in one place is deliberate: `app_state` and the ui never touch the
//! facade's async plumbing, they only call these methods and await them.

#![forbid(unsafe_code)]

use std::future::Future;
use std::path::PathBuf;
use std::sync::Mutex;

use launcher_api::CancelToken;
use launcher_api::{
    AccountInfo, AddContentOutcome, AddContentRequest, AddContentUrlOutcome, AddContentUrlRequest,
    AddStorageRootRequest, ApiError, ApiErrorCode, BackupInfo, BackupRetentionRequest,
    BackupVerification, BundleReport, CheckContentUpdatesRequest, CloneInstanceRequest, Confirm,
    ContentItem, ContentUpdateInfo, CreateBackupRequest, CreateInstanceRequest, DeviceCodePrompt,
    DownloadLimits, DownloadProgress, DownloadRequest, DownloadStats, ExportInstanceRequest,
    ExportOutcome, GcPlan, GcReport, GcRetentionPolicy, ImportInstanceRequest, ImportOutcome,
    InstallRequest, InstallationId, InstallationInfo, InstanceId, InstanceManifest,
    InstanceSummary, IntegrityReport, JavaInstallRequest, JavaRuntimeInfo, LaunchOptions, Launcher,
    LauncherConfig, LauncherEvent, LoaderId, MemorySpec, MetricsSnapshot, NetworkConfig,
    NetworkUpdate, PackDetections, PackExportOptions, PackExportResult, PackForkComparison,
    PackForkOutcome, PackForkRequest, PackImportReview, PackInstallPackRequest, PackInstallResult,
    PackProject, PackProjectVersion, PackPublishPreview, PackPublishRequest, PackPublished,
    PackRemoteLink, PackReviewOptions, PackSearchRequest, PackSearchResults, PackSyncRequest,
    PackSyncResult, PackTagRequest, PackTags, PackTrustReport, PackUpdateReview, PackValidation,
    ProcessId, ProcessRecord, ProcessorConsent, RelocateRequest, RelocationOutcome, RelocationPlan,
    RestoreBackupRequest, RestoreOutcome, RetentionReport, SessionInfo, StorageRootInfo,
    UpdateStorageRootRequest, VersionSummary, WorldBackupInfo, WorldInfo, WorldRestoreOutcome,
};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// How many facade events may wait for the ui before the bridge blocks.
///
/// The facade already throttles progress; this is a second, hard bound so a
/// stalled render loop cannot turn into unbounded memory use.
pub const EVENT_BRIDGE_CAPACITY: usize = 1024;

/// One drain of the bridge never returns more than this; the ui gets a chance to
/// paint between bursts.
const MAX_BATCH: usize = 64;

/// What `Launcher::open` has done so far.
#[derive(Clone)]
enum ClientPhase {
    Opening,
    Ready(std::sync::Arc<Launcher>),
    Failed(ApiError),
}

/// Non-blocking view of the client for the first frames.
#[allow(dead_code)] // AppState mirrors the load state; kept for thin callers
#[derive(Clone)]
pub enum ClientStatus {
    /// Services are still starting.
    Opening,
    /// Commands can run.
    Ready,
    /// Startup failed; show the typed reason.
    Failed(ApiError),
}

/// Editable network policy. Persisted by the facade config; the open services keep
/// the values they were started with, so the UI has to say "applies on restart".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkDraft {
    pub global: usize,
    pub per_host: usize,
    pub requests_per_second: Option<u32>,
    pub connect_timeout_ms: u64,
    pub request_timeout_ms: u64,
    pub max_redirects: usize,
    pub proxy: Option<String>,
    pub offline: bool,
    /// Preserved from the saved config; the settings screen has no toggle yet.
    pub allow_loopback_http: bool,
}

impl NetworkDraft {
    /// Project the persisted config.
    pub fn from_config(config: &LauncherConfig) -> Self {
        Self {
            global: config.network.concurrency.global,
            per_host: config.network.concurrency.per_host,
            requests_per_second: config.network.concurrency.requests_per_second,
            connect_timeout_ms: config.network.connect_timeout_ms,
            request_timeout_ms: config.network.request_timeout_ms,
            max_redirects: config.network.max_redirects,
            proxy: config.network.proxy.clone(),
            offline: config.network.offline,
            allow_loopback_http: config.network.allow_loopback_http,
        }
    }

    /// Turn the draft back into the facade's network policy.
    pub fn to_network_config(&self) -> NetworkConfig {
        NetworkConfig {
            concurrency: launcher_api::ConcurrencyConfig {
                global: self.global,
                per_host: self.per_host,
                requests_per_second: self.requests_per_second,
            },
            connect_timeout_ms: self.connect_timeout_ms,
            request_timeout_ms: self.request_timeout_ms,
            max_redirects: self.max_redirects,
            allow_loopback_http: self.allow_loopback_http,
            proxy: self.proxy.clone(),
            offline: self.offline,
        }
    }
}

/// Supported repair result, projected from the diagnostics report so the UI
/// does not depend on a type the facade keeps internal.
pub struct RepairSummary {
    pub planned: usize,
    pub repaired: usize,
    pub skipped: usize,
    pub unrepaired: usize,
    pub failed: usize,
    pub bytes_downloaded: u64,
    pub duration_ms: u64,
    pub cancelled: bool,
    pub healthy_after: bool,
    pub findings_before: usize,
    pub findings_after: usize,
    pub outcomes: Vec<String>,
}

/// Result of the Microsoft device-code flow.
pub struct MicrosoftLogin {
    /// Fires once Microsoft answers with a code; the ui renders it immediately.
    pub prompt: oneshot::Receiver<DeviceCodePrompt>,
    handle: Option<JoinHandle<Result<AccountInfo, ApiError>>>,
}

impl MicrosoftLogin {
    /// Split into the prompt and the join handle so the ui can render the code
    /// before the flow finishes.
    pub fn into_parts(
        self,
    ) -> (
        oneshot::Receiver<DeviceCodePrompt>,
        Option<JoinHandle<Result<AccountInfo, ApiError>>>,
    ) {
        (self.prompt, self.handle)
    }
}

/// Owns the runtime and the facade.
pub struct LauncherClient {
    runtime: Option<Runtime>,
    handle: Option<Handle>,
    phase: watch::Receiver<ClientPhase>,
    events: tokio::sync::Mutex<mpsc::Receiver<LauncherEvent>>,
    config: LauncherConfig,
    data_root: Result<PathBuf, ApiError>,
}

impl LauncherClient {
    /// Start the runtime and open the facade in the background.
    ///
    /// Returns before `Launcher::open` finishes: the ui shows a loading state and
    /// the event pump reports the outcome through [`Self::status`].
    pub fn start(config: LauncherConfig) -> Result<std::sync::Arc<Self>, String> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("clyro-launcher")
            .enable_all()
            .build()
            .map_err(|error| format!("launcher runtime: {error}"))?;
        let handle = runtime.handle().clone();
        let (event_tx, event_rx) = mpsc::channel(EVENT_BRIDGE_CAPACITY);
        let (phase_tx, phase_rx) = watch::channel(ClientPhase::Opening);
        let data_root = config.resolved_data_root();

        handle.spawn(open_launcher(config.clone(), phase_tx, event_tx));

        Ok(std::sync::Arc::new(Self {
            runtime: Some(runtime),
            handle: Some(handle),
            phase: phase_rx,
            events: tokio::sync::Mutex::new(event_rx),
            config,
            data_root,
        }))
    }

    /// A client whose startup already failed.
    ///
    /// Used only when the OS refuses a thread pool: the window still explains the
    /// typed reason, and every command returns it instead of pretending to work.
    pub fn failed(error: ApiError) -> std::sync::Arc<Self> {
        let (event_tx, event_rx) = mpsc::channel(1);
        drop(event_tx);
        let (_phase_tx, phase_rx) = watch::channel(ClientPhase::Failed(error.clone()));
        std::sync::Arc::new(Self {
            runtime: None,
            handle: None,
            phase: phase_rx,
            events: tokio::sync::Mutex::new(event_rx),
            config: LauncherConfig::default(),
            data_root: Err(error),
        })
    }

    /// Startup configuration this client was opened with.
    pub fn config(&self) -> &LauncherConfig {
        &self.config
    }

    /// Absolute data root, when the configuration resolved.
    pub fn data_root(&self) -> Result<PathBuf, ApiError> {
        self.data_root.clone()
    }

    /// Whether a Microsoft client id was configured when the launcher opened.
    #[allow(dead_code)] // the settings screen shows the saved flag from AppState
    pub fn microsoft_configured(&self) -> bool {
        self.config.client_id.is_some()
    }

    /// Whether the launcher was opened in offline mode.
    #[allow(dead_code)] // AppState carries the effective flag for the banner
    pub fn offline(&self) -> bool {
        self.config.network.offline
    }

    /// Non-blocking startup state.
    #[allow(dead_code)] // AppState mirrors it; kept for callers that only hold the client
    pub fn status(&self) -> ClientStatus {
        let phase = self.phase.borrow().clone();
        match phase {
            ClientPhase::Opening => ClientStatus::Opening,
            ClientPhase::Ready(_) => ClientStatus::Ready,
            ClientPhase::Failed(error) => ClientStatus::Failed(error),
        }
    }

    /// Resolve once the facade is open, or with the typed startup failure.
    pub async fn ready(&self) -> Result<(), ApiError> {
        wait_ready(self.phase.clone()).await.map(|_| ())
    }

    // ---- event bridge -----------------------------------------------------

    /// Wait for at least one event, then drain what is already queued.
    ///
    /// An empty vector means the bridge is gone (startup failed or the client is
    /// shutting down); the ui pump stops there.
    pub async fn next_events(&self) -> Vec<LauncherEvent> {
        let mut receiver = self.events.lock().await;
        let Some(first) = receiver.recv().await else {
            return Vec::new();
        };
        let mut batch = vec![first];
        while batch.len() < MAX_BATCH {
            match receiver.try_recv() {
                Ok(event) => batch.push(event),
                Err(_) => break,
            }
        }
        batch
    }

    // ---- runtime plumbing -------------------------------------------------

    fn spawn_on<F, Fut, T>(&self, work: F) -> Option<JoinHandle<Result<T, ApiError>>>
    where
        F: FnOnce(std::sync::Arc<Launcher>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, ApiError>> + Send + 'static,
        T: Send + 'static,
    {
        let phase = self.phase.clone();
        let handle = self.handle.as_ref()?;
        Some(handle.spawn(async move {
            let launcher = wait_ready(phase).await?;
            work(launcher).await
        }))
    }

    fn failure(&self) -> ApiError {
        match &*self.phase.borrow() {
            ClientPhase::Failed(error) => error.clone(),
            _ => ApiError::new(ApiErrorCode::Internal, "the launcher client has no runtime"),
        }
    }

    async fn call<F, Fut, T>(&self, work: F) -> Result<T, ApiError>
    where
        F: FnOnce(std::sync::Arc<Launcher>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, ApiError>> + Send + 'static,
        T: Send + 'static,
    {
        let Some(join) = self.spawn_on(work) else {
            return Err(self.failure());
        };
        match join.await {
            Ok(result) => result,
            Err(error) => Err(ApiError::internal(format!(
                "launcher command task failed: {error}"
            ))),
        }
    }

    fn launcher(&self) -> Option<std::sync::Arc<Launcher>> {
        match &*self.phase.borrow() {
            ClientPhase::Ready(launcher) => Some(launcher.clone()),
            _ => None,
        }
    }

    // ---- snapshots --------------------------------------------------------

    /// Every indexed instance.
    pub async fn list_instances(&self) -> Result<Vec<InstanceSummary>, ApiError> {
        self.call(|launcher| async move { launcher.list_instances().await })
            .await
    }

    /// One manifest by raw id.
    pub async fn instance(&self, id: String) -> Result<InstanceManifest, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.instance(&id).await
        })
        .await
    }

    /// Newest installation attempt for one instance.
    pub async fn latest_installation(
        &self,
        id: String,
    ) -> Result<Option<InstallationInfo>, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.latest_installation(&id).await
        })
        .await
    }

    /// Per-instance heap override, or `None` when the manifest value applies.
    pub async fn instance_memory(&self, id: String) -> Result<Option<MemorySpec>, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.instance_memory(&id).await
        })
        .await
    }

    /// Persist the per-instance heap override.
    pub async fn set_instance_memory(
        &self,
        id: String,
        memory: MemorySpec,
    ) -> Result<(), ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.set_instance_memory(&id, memory).await
        })
        .await
    }

    // ---- content / worlds -------------------------------------------------

    /// Mods, packs and datapacks of one instance.
    pub async fn list_content(&self, id: String) -> Result<Vec<ContentItem>, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.list_content(&id).await
        })
        .await
    }

    /// Copy local files or pack folders into the game directory.
    pub async fn add_content(
        &self,
        request: AddContentRequest,
    ) -> Result<AddContentOutcome, ApiError> {
        self.call(move |launcher| async move { launcher.add_content(request).await })
            .await
    }

    /// Download one file and install it into the game directory.
    pub async fn add_content_from_url(
        &self,
        request: AddContentUrlRequest,
    ) -> Result<AddContentUrlOutcome, ApiError> {
        self.call(move |launcher| async move { launcher.add_content_from_url(request).await })
            .await
    }

    /// Enable or disable one content entry.
    pub async fn toggle_content(
        &self,
        id: String,
        relative_path: String,
    ) -> Result<ContentItem, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.toggle_content(&id, &relative_path).await
        })
        .await
    }

    /// Delete one content entry after an explicit confirmation.
    pub async fn delete_content(
        &self,
        id: String,
        relative_path: String,
        confirm: Confirm,
    ) -> Result<(), ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.delete_content(&id, &relative_path, &confirm).await
        })
        .await
    }

    /// Hash lookup of installed jars against Modrinth.
    pub async fn check_content_updates(
        &self,
        request: CheckContentUpdatesRequest,
    ) -> Result<Vec<ContentUpdateInfo>, ApiError> {
        self.call(move |launcher| async move { launcher.check_content_updates(request).await })
            .await
    }

    /// Worlds under `saves/`.
    pub async fn list_worlds(&self, id: String) -> Result<Vec<WorldInfo>, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.list_worlds(&id).await
        })
        .await
    }

    /// Create a single-world archive.
    pub async fn backup_world(&self, id: String, world: String) -> Result<BackupInfo, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.backup_world(&id, &world).await
        })
        .await
    }

    /// Single-world archives, optionally one world only.
    pub async fn list_world_backups(
        &self,
        id: String,
        world: Option<String>,
    ) -> Result<Vec<WorldBackupInfo>, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.list_world_backups(&id, world.as_deref()).await
        })
        .await
    }

    /// Restore one world from a chosen archive.
    pub async fn restore_world(
        &self,
        id: String,
        world: String,
        backup_id: String,
    ) -> Result<WorldRestoreOutcome, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.restore_world(&id, &world, &backup_id).await
        })
        .await
    }

    /// Open a world folder in the OS file manager.
    pub async fn open_world_folder(&self, id: String, world: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.open_world_folder(&id, &world).await
        })
        .await
    }

    /// Processes this launcher session knows (running or finished).
    pub fn processes(&self) -> Vec<ProcessRecord> {
        self.launcher()
            .map(|launcher| launcher.processes())
            .unwrap_or_default()
    }

    /// Download queue snapshot.
    pub async fn downloads(&self) -> Vec<DownloadProgress> {
        match self.launcher() {
            Some(launcher) => launcher.downloads().await,
            None => Vec::new(),
        }
    }

    /// Aggregate queue counters.
    #[allow(dead_code)] // no screen shows aggregate counters yet
    pub async fn download_stats(&self) -> Option<DownloadStats> {
        match self.launcher() {
            Some(launcher) => Some(launcher.download_stats().await),
            None => None,
        }
    }

    /// Advertised queue limits.
    pub fn download_limits(&self) -> Option<DownloadLimits> {
        self.launcher().map(|launcher| launcher.download_limits())
    }

    /// Stored accounts.
    pub async fn accounts(&self) -> Result<Vec<AccountInfo>, ApiError> {
        self.call(|launcher| async move { launcher.accounts().await })
            .await
    }

    /// Active session facts (never the token).
    pub async fn active_session(&self) -> Result<Option<SessionInfo>, ApiError> {
        self.call(|launcher| async move { launcher.active_session().await })
            .await
    }

    /// Minecraft version catalog.
    pub async fn minecraft_versions(&self) -> Result<Vec<VersionSummary>, ApiError> {
        self.call(|launcher| async move { launcher.minecraft_versions().await })
            .await
    }

    /// Game versions a loader supports.
    pub async fn loader_game_versions(&self, loader: LoaderId) -> Result<Vec<String>, ApiError> {
        self.call(move |launcher| async move { launcher.loader_game_versions(&loader).await })
            .await
    }

    /// Loader releases for one game version.
    pub async fn loader_versions(
        &self,
        loader: LoaderId,
        game: String,
    ) -> Result<Vec<launcher_api::LoaderVersionInfo>, ApiError> {
        self.call(move |launcher| async move { launcher.loader_versions(&loader, &game).await })
            .await
    }

    /// Registered Java runtimes.
    pub async fn java_runtimes(&self) -> Result<Vec<JavaRuntimeInfo>, ApiError> {
        self.call(|launcher| async move { launcher.java_runtimes().await })
            .await
    }

    /// Storage roots with live health.
    pub async fn storage_roots(&self) -> Result<Vec<StorageRootInfo>, ApiError> {
        self.call(|launcher| async move { launcher.storage_roots().await })
            .await
    }

    /// GC dry-run: nothing is deleted.
    pub async fn gc_plan(&self) -> Result<GcPlan, ApiError> {
        self.call(|launcher| async move { launcher.gc_plan(GcRetentionPolicy::default()).await })
            .await
    }

    /// Delete a reviewed GC plan, stopping between candidates when cancelled.
    pub async fn gc_apply_cancellable(
        &self,
        plan: GcPlan,
        token: CancelToken,
    ) -> Result<GcReport, ApiError> {
        self.call(
            move |launcher| async move { launcher.gc_apply_cancellable(&plan, Some(token)).await },
        )
        .await
    }

    /// Java major a Minecraft version requires, straight from its document.
    pub async fn java_major_for_version(&self, game: String) -> Result<u32, ApiError> {
        self.call(move |launcher| async move {
            let document = launcher.minecraft_version(&game).await?;
            Ok(document.java_major())
        })
        .await
    }

    /// Discover managed and system runtimes.
    pub async fn discover_java(&self) -> Result<Vec<JavaRuntimeInfo>, ApiError> {
        self.call(|launcher| async move { launcher.discover_java().await })
            .await
    }

    /// Install a managed or Adoptium runtime.
    pub async fn install_java(
        &self,
        request: JavaInstallRequest,
    ) -> Result<JavaRuntimeInfo, ApiError> {
        self.call(move |launcher| async move { launcher.install_java(request).await })
            .await
    }

    /// Verify one registered runtime still runs.
    pub async fn verify_java(&self, id: String) -> Result<launcher_api::JavaCheckInfo, ApiError> {
        self.call(move |launcher| async move { launcher.verify_java(&id).await })
            .await
    }

    /// Remove a managed runtime and its directory.
    pub async fn remove_java(&self, id: String) -> Result<bool, ApiError> {
        self.call(move |launcher| async move { launcher.remove_java(&id).await })
            .await
    }

    /// Every indexed manifest. Used by the usage guards and Java compatibility.
    pub async fn manifests(&self) -> Result<Vec<InstanceManifest>, ApiError> {
        self.call(|launcher| async move {
            let mut out = Vec::new();
            for summary in launcher.list_instances().await? {
                out.push(launcher.instance(&summary.id).await?);
            }
            Ok(out)
        })
        .await
    }

    // ---- storage roots and maintenance ------------------------------------

    /// Add one configured root.
    pub async fn add_storage_root(
        &self,
        request: AddStorageRootRequest,
    ) -> Result<StorageRootInfo, ApiError> {
        self.call(move |launcher| async move { launcher.add_storage_root(request).await })
            .await
    }

    /// Enable, disable or reprioritize a root.
    pub async fn update_storage_root(
        &self,
        request: UpdateStorageRootRequest,
    ) -> Result<StorageRootInfo, ApiError> {
        self.call(move |launcher| async move { launcher.update_storage_root(request).await })
            .await
    }

    /// Drop a root from the configuration. Artifact rows are kept.
    pub async fn remove_storage_root(&self, id: String) -> Result<(), ApiError> {
        self.call(
            move |launcher| async move { launcher.remove_storage_root(&id).await.map(|_| ()) },
        )
        .await
    }

    /// Estimate a relocation without moving anything.
    pub async fn relocate_plan(
        &self,
        request: RelocateRequest,
    ) -> Result<RelocationPlan, ApiError> {
        self.call(move |launcher| async move { launcher.relocate_plan(request).await })
            .await
    }

    /// Apply a relocation plan; cancellation is only honoured before the copy starts.
    pub async fn relocate_apply_cancellable(
        &self,
        plan: RelocationPlan,
        token: CancelToken,
    ) -> Result<RelocationOutcome, ApiError> {
        self.call(move |launcher| async move {
            launcher
                .relocate_apply_cancellable(&plan, Some(token))
                .await
        })
        .await
    }

    /// Backups, optionally filtered to one instance.
    pub async fn backups(&self, instance: Option<String>) -> Result<Vec<BackupInfo>, ApiError> {
        self.call(move |launcher| async move { launcher.backups(instance.as_deref()).await })
            .await
    }

    /// Create one backup, abandoning the temporary archive when cancelled.
    pub async fn backup_create_cancellable(
        &self,
        request: CreateBackupRequest,
        token: CancelToken,
    ) -> Result<BackupInfo, ApiError> {
        self.call(move |launcher| async move {
            launcher
                .backup_create_cancellable(request, Some(token))
                .await
        })
        .await
    }

    /// Verify one archive without restoring it.
    pub async fn backup_verify(&self, id: String) -> Result<BackupVerification, ApiError> {
        self.call(move |launcher| async move { launcher.backup_verify(&id).await })
            .await
    }

    /// Restore an archive.
    pub async fn restore_backup(
        &self,
        request: RestoreBackupRequest,
    ) -> Result<RestoreOutcome, ApiError> {
        self.call(move |launcher| async move { launcher.restore_backup(request).await })
            .await
    }

    /// Delete one archive file and its row.
    pub async fn delete_backup(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.delete_backup(&id).await })
            .await
    }

    /// Apply the retention policy.
    pub async fn backup_retention(
        &self,
        request: BackupRetentionRequest,
    ) -> Result<RetentionReport, ApiError> {
        self.call(move |launcher| async move { launcher.backup_retention(request).await })
            .await
    }

    /// Export an instance archive.
    pub async fn export_instance(
        &self,
        request: ExportInstanceRequest,
    ) -> Result<ExportOutcome, ApiError> {
        self.call(move |launcher| async move { launcher.export_instance(request).await })
            .await
    }

    /// Import an archive, instance directory or game directory.
    pub async fn import_instance(
        &self,
        request: ImportInstanceRequest,
    ) -> Result<ImportOutcome, ApiError> {
        self.call(move |launcher| async move { launcher.import_instance(request).await })
            .await
    }

    /// Read-only integrity scan for one instance.
    pub async fn integrity_scan(&self, id: String) -> Result<IntegrityReport, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.integrity_scan(&id).await
        })
        .await
    }

    /// Repair what a scan found. Never touches user data.
    ///
    /// the facade's repair future carries a tracing span guard across an await,
    /// which makes it `!Send`; it therefore runs on a blocking thread entered on
    /// the same runtime instead of the regular `call` path.
    /// Repair one instance, stopping between files when the token is cancelled.
    pub async fn repair_instance_cancellable(
        &self,
        id: String,
        token: CancelToken,
    ) -> Result<RepairSummary, ApiError> {
        self.repair_instance_with(id, Some(token)).await
    }

    async fn repair_instance_with(
        &self,
        id: String,
        token: Option<CancelToken>,
    ) -> Result<RepairSummary, ApiError> {
        let Some(launcher) = self.launcher() else {
            return Err(self.failure());
        };
        let Some(handle) = self.handle.clone() else {
            return Err(self.failure());
        };
        let entered = handle.clone();
        let join = handle.spawn_blocking(move || {
            entered.block_on(async move {
                let id = InstanceId::parse(&id)?;
                launcher.repair_instance_cancellable(&id, token).await
            })
        });
        let report = match join.await {
            Ok(result) => result?,
            Err(error) => {
                return Err(ApiError::internal(format!("repair task failed: {error}")));
            }
        };
        Ok(RepairSummary {
            planned: report.planned,
            repaired: report.repaired,
            skipped: report.skipped,
            unrepaired: report.unrepaired,
            failed: report.failed,
            bytes_downloaded: report.bytes_downloaded,
            duration_ms: report.duration_ms,
            cancelled: report.cancelled,
            healthy_after: report.after.is_healthy(),
            findings_before: report.before.findings.len(),
            findings_after: report.after.findings.len(),
            outcomes: report
                .outcomes
                .iter()
                .map(|outcome| {
                    format!(
                        "{} · {:?} · {:?}",
                        outcome.label, outcome.status, outcome.action
                    )
                })
                .collect(),
        })
    }

    // ---- instance commands ------------------------------------------------

    /// Create the instance directory and index row.
    pub async fn create_instance(
        &self,
        request: CreateInstanceRequest,
    ) -> Result<InstanceId, ApiError> {
        self.call(move |launcher| async move { launcher.create_instance(request).await })
            .await
    }

    /// Install the pinned game/loader into an existing instance.
    pub async fn install(
        &self,
        request: InstallRequest,
    ) -> Result<launcher_api::InstallationId, ApiError> {
        self.call(move |launcher| async move { launcher.install(request).await })
            .await
    }

    /// Re-run the pinned game/loader plan, reusing the stored plan when it matches.
    pub async fn update_installation(
        &self,
        id: String,
        processors: ProcessorConsent,
    ) -> Result<InstallationId, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.update_installation(&id, processors).await
        })
        .await
    }

    /// Continue a paused or interrupted attempt. Progress arrives as install events.
    pub async fn resume_installation(&self, installation_id: String) -> Result<(), ApiError> {
        self.call(
            move |launcher| async move { launcher.resume_installation(&installation_id).await },
        )
        .await
    }

    /// Ask a running attempt to cancel at the next safe point.
    pub async fn cancel_installation(&self, installation_id: String) -> Result<(), ApiError> {
        self.call(
            move |launcher| async move { launcher.cancel_installation(&installation_id).await },
        )
        .await
    }

    /// Rename without touching the id or directory.
    pub async fn rename_instance(
        &self,
        id: String,
        name: String,
    ) -> Result<InstanceManifest, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.rename_instance(&id, name).await
        })
        .await
    }

    /// Delete after explicit confirmation.
    pub async fn delete_instance(&self, id: String, confirm: Confirm) -> Result<bool, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.delete_instance(&id, &confirm).await
        })
        .await
    }

    /// Clone an instance into a new id.
    pub async fn clone_instance(
        &self,
        request: CloneInstanceRequest,
    ) -> Result<InstanceId, ApiError> {
        self.call(move |launcher| async move { launcher.clone_instance(request).await })
            .await
    }

    /// Spawn the game and return the launcher process id.
    pub async fn launch(&self, id: String, options: LaunchOptions) -> Result<ProcessId, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.launch(&id, options).await
        })
        .await
    }

    /// Stop a running process gracefully.
    pub async fn stop_process(&self, id: ProcessId) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.stop_process(id).await })
            .await
    }

    /// Force-kill a running process.
    #[allow(dead_code)] // the ui only offers the graceful stop path for now
    pub async fn kill_process(&self, id: ProcessId) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.kill_process(id).await })
            .await
    }

    /// Open the instance directory.
    pub async fn open_instance_folder(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.open_instance_folder(&id).await
        })
        .await
    }

    /// Open the game directory.
    pub async fn open_game_folder(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.open_game_folder(&id).await
        })
        .await
    }

    /// Open the log directory.
    pub async fn open_logs(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&id)?;
            launcher.open_logs(&id).await
        })
        .await
    }

    // ---- downloads --------------------------------------------------------

    /// Pause a queued or active transfer.
    pub async fn pause_download(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.pause_download(&id).await })
            .await
    }

    /// Resume a paused transfer.
    pub async fn resume_download(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.resume_download(&id).await })
            .await
    }

    /// Cancel a transfer and drop its partial file.
    pub async fn cancel_download(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.cancel_download(&id).await })
            .await
    }

    /// Retry a failed or cancelled transfer.
    pub async fn retry_download(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.retry_download(&id).await })
            .await
    }

    /// Remove a terminal task row.
    pub async fn remove_download(&self, id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.remove_download(&id).await })
            .await
    }

    /// Drop finished rows.
    pub async fn clear_finished_downloads(&self) -> Result<usize, ApiError> {
        self.call(|launcher| async move { launcher.clear_finished_downloads(0).await })
            .await
    }

    /// Enqueue one real transfer.
    pub async fn enqueue_download(&self, request: DownloadRequest) -> Result<String, ApiError> {
        self.call(move |launcher| async move { launcher.enqueue_download(request).await })
            .await
    }

    // ---- accounts ---------------------------------------------------------

    /// Create an offline profile.
    pub async fn add_offline_account(&self, username: String) -> Result<AccountInfo, ApiError> {
        self.call(move |launcher| async move { launcher.add_offline_account(&username).await })
            .await
    }

    /// Select or clear the active account.
    pub async fn set_active_account(&self, id: Option<Uuid>) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.set_active_account(id).await })
            .await
    }

    /// Remove an account and its stored credentials.
    pub async fn remove_account(&self, id: Uuid) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.remove_account(id).await })
            .await
    }

    /// Refresh one Microsoft session.
    #[allow(dead_code)] // accounts refresh themselves on the device-code flow
    pub async fn refresh_account(&self, id: Uuid) -> Result<AccountInfo, ApiError> {
        self.call(move |launcher| async move { launcher.refresh_account(id).await })
            .await
    }

    /// Start the device-code flow. The prompt arrives before the flow finishes.
    pub fn microsoft_login(&self) -> MicrosoftLogin {
        let (prompt_tx, prompt_rx) = oneshot::channel();
        let slot = std::sync::Arc::new(Mutex::new(Some(prompt_tx)));
        let handle = self.spawn_on(move |launcher| {
            let slot = slot.clone();
            async move {
                launcher
                    .add_microsoft_account(move |prompt| {
                        let sender = slot
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .take();
                        if let Some(sender) = sender {
                            let _ = sender.send(prompt);
                        }
                    })
                    .await
            }
        });
        MicrosoftLogin {
            prompt: prompt_rx,
            handle,
        }
    }

    // ---- modpacks ---------------------------------------------------------
    //
    // every pack command goes through the facade; this layer only moves owned
    // arguments into the runtime and awaits the typed result. cancellation is
    // cooperative: the token is created here, handed to the facade and kept by
    // the caller so the ui can flip it without blocking a frame.

    /// Catalog search across the requested providers.
    pub async fn search_pack_projects(
        &self,
        request: PackSearchRequest,
    ) -> Result<PackSearchResults, ApiError> {
        self.call(move |launcher| async move { launcher.search_projects(request).await })
            .await
    }

    /// One catalog project by provider id or slug.
    #[allow(dead_code)] // rows already carry the project; kept for a detail refresh
    pub async fn pack_project(
        &self,
        provider: String,
        id: String,
    ) -> Result<PackProject, ApiError> {
        self.call(move |launcher| async move { launcher.project(&provider, &id).await })
            .await
    }

    /// Every published version of a catalog project.
    pub async fn pack_project_versions(
        &self,
        provider: String,
        id: String,
    ) -> Result<Vec<PackProjectVersion>, ApiError> {
        self.call(move |launcher| async move { launcher.project_versions(&provider, &id).await })
            .await
    }

    /// Tag lists for the filter pickers.
    #[allow(dead_code)] // loaders/tags come from the existing metadata catalog for now
    pub async fn pack_tags(&self, request: PackTagRequest) -> Result<PackTags, ApiError> {
        self.call(move |launcher| async move { launcher.tags(request).await })
            .await
    }

    /// Runs every structural probe on a local file or directory.
    pub async fn detect_pack_import(&self, path: String) -> Result<PackDetections, ApiError> {
        self.call(move |launcher| async move { launcher.detect_import(path).await })
            .await
    }

    /// Imports and reviews a pack without installing anything.
    pub async fn review_pack_import(
        &self,
        path: String,
        options: PackReviewOptions,
    ) -> Result<PackImportReview, ApiError> {
        self.call(move |launcher| async move { launcher.import_review(path, &options).await })
            .await
    }

    /// A fresh cancellation handle. Only the install and sync commands use it.
    pub fn cancel_token() -> CancelToken {
        CancelToken::new()
    }

    /// Install an imported pack into an instance. Progress arrives as pack events.
    pub async fn install_pack(
        &self,
        request: PackInstallPackRequest,
        token: CancelToken,
    ) -> Result<PackInstallResult, ApiError> {
        self.call(move |launcher| async move { launcher.install_pack(request, Some(token)).await })
            .await
    }

    /// Follow a remote release without installing anything.
    #[allow(dead_code)] // wired to the fork dialog's "follow upstream" action
    pub async fn attach_pack(
        &self,
        instance_id: String,
        remote: PackRemoteLink,
    ) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.attach_pack(&instance_id, remote).await })
            .await
    }

    /// Stop following a remote. Installed files stay on disk.
    pub async fn detach_pack(&self, instance_id: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.detach_pack(&instance_id).await })
            .await
    }

    /// Review the newest release of an instance's remote.
    pub async fn check_pack_updates(
        &self,
        instance_id: String,
    ) -> Result<PackUpdateReview, ApiError> {
        self.call(move |launcher| async move { launcher.check_pack_updates(&instance_id).await })
            .await
    }

    /// Apply (or dry-run) the newest remote release.
    pub async fn sync_pack(
        &self,
        instance_id: String,
        request: PackSyncRequest,
        token: CancelToken,
    ) -> Result<PackSyncResult, ApiError> {
        self.call(move |launcher| async move {
            launcher.sync_pack(&instance_id, request, Some(token)).await
        })
        .await
    }

    /// Restore the newest saved release.
    pub async fn rollback_pack(
        &self,
        instance_id: String,
        release: Option<String>,
    ) -> Result<PackSyncResult, ApiError> {
        self.call(
            move |launcher| async move { launcher.rollback_pack(&instance_id, release).await },
        )
        .await
    }

    /// Write an installed pack into another format.
    pub async fn export_pack(
        &self,
        instance_id: String,
        format: String,
        options: PackExportOptions,
    ) -> Result<PackExportResult, ApiError> {
        self.call(move |launcher| async move {
            launcher.export_pack(&instance_id, &format, options).await
        })
        .await
    }

    /// Build the publish plan without touching the network host.
    pub async fn preview_pack_publish(
        &self,
        request: PackPublishRequest,
    ) -> Result<PackPublishPreview, ApiError> {
        self.call(move |launcher| async move { launcher.preview_publish(&request).await })
            .await
    }

    /// Publish (or dry-run) a pack.
    pub async fn publish_pack(
        &self,
        request: PackPublishRequest,
    ) -> Result<PackPublished, ApiError> {
        self.call(move |launcher| async move { launcher.publish_pack(request).await })
            .await
    }

    /// Clone an upstream pack and compare it with an instance.
    pub async fn fork_pack(&self, request: PackForkRequest) -> Result<PackForkOutcome, ApiError> {
        self.call(move |launcher| async move { launcher.fork_pack(request).await })
            .await
    }

    /// Compare an instance with its upstream without changing anything.
    pub async fn compare_fork(
        &self,
        instance_id: String,
        request: PackForkRequest,
    ) -> Result<PackForkComparison, ApiError> {
        self.call(move |launcher| async move {
            let id = InstanceId::parse(&instance_id)?;
            launcher.compare_fork(&id, &request).await
        })
        .await
    }

    /// Validate a local pack without installing it.
    pub async fn validate_pack(&self, path: String) -> Result<PackValidation, ApiError> {
        self.call(move |launcher| async move { launcher.validate_pack(path).await })
            .await
    }

    /// Archive safety, source trust and per-format loss for a local pack.
    pub async fn pack_trust_report(&self, path: String) -> Result<PackTrustReport, ApiError> {
        self.call(move |launcher| async move { launcher.trust_report(path).await })
            .await
    }

    /// Store a provider key in the OS credential store. The value is never read back.
    pub async fn set_provider_api_key(
        &self,
        provider: String,
        key: String,
    ) -> Result<(), ApiError> {
        self.call(
            move |launcher| async move { launcher.set_provider_api_key(&provider, key).await },
        )
        .await
    }

    /// Remove a provider key. A missing key is not an error.
    pub async fn remove_provider_api_key(&self, provider: String) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.remove_provider_api_key(&provider).await })
            .await
    }

    /// Whether a provider key is stored, never the value.
    pub async fn has_provider_api_key(&self, provider: String) -> Result<bool, ApiError> {
        self.call(move |launcher| async move { launcher.has_provider_api_key(&provider).await })
            .await
    }

    /// Manifests of every indexed instance, for the packs that reference one.
    ///
    /// `InstanceSummary` does not carry the pack link, so the list of pack-owned
    /// instances comes from the manifests themselves. Local DB reads only.
    pub async fn pack_manifests(&self) -> Result<Vec<InstanceManifest>, ApiError> {
        self.call(|launcher| async move {
            let mut out = Vec::new();
            for summary in launcher.list_instances().await? {
                let manifest = launcher.instance(&summary.id).await?;
                if manifest.pack.is_some() {
                    out.push(manifest);
                }
            }
            Ok(out)
        })
        .await
    }

    // ---- diagnostics ------------------------------------------------------

    /// Last lines of the launcher log or one instance's game log.
    pub async fn logs_tail(
        &self,
        instance: Option<String>,
        lines: usize,
    ) -> Result<Vec<String>, ApiError> {
        self.call(move |launcher| async move {
            let id = match instance {
                Some(value) => Some(InstanceId::parse(&value)?),
                None => None,
            };
            launcher.logs_tail(id.as_ref(), lines).await
        })
        .await
    }

    /// Metrics snapshot. A snapshot only locks the registry, no I/O.
    pub fn metrics_snapshot(&self) -> Option<MetricsSnapshot> {
        self.launcher().map(|launcher| launcher.metrics_snapshot())
    }

    /// Write the redacted support ZIP.
    pub async fn export_diagnostic_bundle(
        &self,
        destination: String,
    ) -> Result<BundleReport, ApiError> {
        let destination = PathBuf::from(destination);
        self.call(
            move |launcher| async move { launcher.export_diagnostic_bundle(destination).await },
        )
        .await
    }

    // ---- settings ---------------------------------------------------------

    /// Apply and persist a network policy through the facade.
    ///
    /// Concurrency and rate apply to the running scheduler immediately; the
    /// returned update names everything that still needs a restart.
    pub async fn update_network_settings(
        &self,
        network: NetworkConfig,
    ) -> Result<NetworkUpdate, ApiError> {
        self.call(move |launcher| async move { launcher.update_network_settings(network) })
            .await
    }

    /// Persist the default Java major for instances that do not pin one.
    pub async fn set_default_java(&self, major: u16) -> Result<(), ApiError> {
        self.call(move |launcher| async move { launcher.set_default_java(major) })
            .await
    }

    /// Write a Microsoft client id into the launcher configuration.
    ///
    /// The auth manager captured its client id when the launcher opened, so a new
    /// value applies on the next start; the caller must say so in the ui.
    pub fn save_client_id(&self, client_id: &str) -> Result<(), ApiError> {
        let data_root = self.data_root()?;
        let path = LauncherConfig::path_in(&data_root);
        let mut config = LauncherConfig::load_or_default(&path)?;
        let trimmed = client_id.trim().to_owned();
        if trimmed.is_empty() {
            return Err(ApiError::invalid("client id is empty"));
        }
        config.data_root = Some(data_root);
        config.client_id = Some(trimmed);
        config.save(&path)
    }

    /// Pretty data root for the settings screen, or the error text.
    #[allow(dead_code)] // AppState keeps the resolved label
    pub fn data_root_label(&self) -> String {
        match self.data_root() {
            Ok(path) => path.display().to_string(),
            Err(error) => format!("unavailable: {}", error.message),
        }
    }

    /// Stop background work. Only used on teardown paths that can await.
    #[allow(dead_code)] // Drop already tears the runtime down; kept for tests
    pub async fn shutdown(&self) {
        if let Some(launcher) = self.launcher() {
            let _ = launcher.shutdown().await;
        }
    }
}

impl Drop for LauncherClient {
    fn drop(&mut self) {
        // dropping a multi-thread runtime joins its tasks, and the facade pumps
        // never end on their own; shutdown_background avoids a hung window close.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

async fn wait_ready(
    mut phase: watch::Receiver<ClientPhase>,
) -> Result<std::sync::Arc<Launcher>, ApiError> {
    loop {
        let current = phase.borrow_and_update().clone();
        match current {
            ClientPhase::Ready(launcher) => return Ok(launcher),
            ClientPhase::Failed(error) => return Err(error),
            ClientPhase::Opening => {
                if phase.changed().await.is_err() {
                    return Err(ApiError::new(
                        ApiErrorCode::Internal,
                        "launcher client stopped before it was ready",
                    ));
                }
            }
        }
    }
}

async fn open_launcher(
    config: LauncherConfig,
    phase: watch::Sender<ClientPhase>,
    event_tx: mpsc::Sender<LauncherEvent>,
) {
    match Launcher::open(config).await {
        Ok(launcher) => {
            let mut events = launcher.subscribe();
            tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(event) => {
                            if event_tx.send(event).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            let _ = phase.send(ClientPhase::Ready(std::sync::Arc::new(launcher)));
        }
        Err(error) => {
            let _ = phase.send(ClientPhase::Failed(error));
        }
    }
}
