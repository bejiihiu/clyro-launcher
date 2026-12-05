//! The facade object: open, subscribe, recover and shut down.
//!
//! One [`Launcher`] owns the process-wide services (database, storage, downloads,
//! metadata clients, installer, runtimes, launch processes, backups, diagnostics and
//! auth). Commands are implemented on `Launcher` in the sibling modules; this file
//! wires them together and supervises the event pumps.
//!
//! The design is deliberately a supervisor, not a second engine: every workflow stays
//! in the crate that owns its invariants, and this layer only maps commands and events
//! into stable UI-facing types.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use launcher_backup::BackupManager;
use launcher_core::{BroadcastEventSink, DomainEvent, EventSink, InstanceId, InstanceManager};
use launcher_db::Database;
use launcher_diagnostics::events::EventMetricsBridge;
use launcher_diagnostics::integrity::IntegrityService;
use launcher_diagnostics::logging::{self, LoggingGuard};
use launcher_diagnostics::metrics::MetricsRegistry;
use launcher_download::{
    DownloadManager, DownloadManagerConfig, HttpConfig as DownloadHttpConfig, HttpTransport,
    Transport,
};
use launcher_install::{CancelToken, InstallEngine, InstallEvent, LoaderRegistry};
use launcher_launch::{
    BroadcastLaunchEvents, LaunchEvent, LaunchEventSink, ProcessManager, ProcessManagerConfig,
};
use launcher_metadata::{
    FabricConfig, FabricMetadata, ForgeConfig, ForgeMetadata, HttpConfig as MetadataHttpConfig,
    MojangConfig, MojangMetadata, NeoForgeConfig, NeoForgeMetadata, QuiltConfig, QuiltMetadata,
    RetryConfig,
};
use launcher_resolver::DependencyResolver;
use launcher_runtime::{HttpSettings, RuntimeManager, RuntimeManagerConfig};
use launcher_storage::{
    CasStore, GarbageCollector, LocalStorage, StorageCategory, StorageConfig, StorageManager,
    TransactionManager,
};
use launcher_utils::{FileLock, OperationId, RetryPolicy, now_unix};
use minecraft_auth::{AuthManager, JsonFileStorage, KeyringSecretStore};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::config::LauncherConfig;
use crate::error::{ApiError, ApiErrorCode};
use crate::events::{
    DiagnosticLevel, DownloadEventView, LauncherEvent, ProcessEventView, ProgressThrottle,
    RuntimeEventView,
};

/// Capacity of the facade event channel. Slow UI subscribers drop the oldest events.
pub const EVENT_BUFFER: usize = 4096;

/// Summary of download queue recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadRecoverySummary {
    /// Rows verified as complete.
    pub completed: usize,
    /// Rows dropped as unusable.
    pub dropped: usize,
    /// Partial files truncated because they exceeded the expected size.
    pub truncated: usize,
    /// Rows requeued.
    pub requeued: usize,
}

/// One installation attempt classified during startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallationRecoveryEntry {
    /// Attempt id.
    pub installation_id: String,
    /// Owning instance.
    pub instance_id: String,
    /// `already_committed` or `needs_resume`.
    pub action: String,
    /// Live generation, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// Whether partial staging was rolled back.
    pub rolled_back: bool,
}

/// One instance root's transaction recovery result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionRecoverySummary {
    /// Instance root.
    pub root: PathBuf,
    /// Number of journal decisions.
    pub entries: usize,
}

/// What startup recovery did. Always typed; never a free-form log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupReport {
    /// Data root that was opened.
    pub data_root: PathBuf,
    /// Unix seconds when recovery started.
    pub started_at: i64,
    /// Download queue recovery.
    pub downloads: DownloadRecoverySummary,
    /// Active installations classified by the engine.
    pub installations: Vec<InstallationRecoveryEntry>,
    /// Transaction recovery per instance root.
    pub transactions: Vec<TransactionRecoverySummary>,
    /// Running GC jobs marked failed.
    pub gc_jobs_recovered: usize,
    /// Advisory lock files reaped because no process held them.
    pub stale_locks_removed: usize,
    /// Non-fatal recovery problems.
    pub warnings: Vec<String>,
}

impl StartupReport {
    /// Empty report used before recovery finishes.
    pub fn empty(data_root: PathBuf) -> Self {
        Self {
            data_root,
            started_at: now_unix(),
            downloads: DownloadRecoverySummary::default(),
            installations: Vec::new(),
            transactions: Vec::new(),
            gc_jobs_recovered: 0,
            stale_locks_removed: 0,
            warnings: Vec::new(),
        }
    }
}

/// The metadata clients the facade holds.
pub(crate) struct MetadataClients {
    pub(crate) mojang: Arc<MojangMetadata>,
    pub(crate) fabric: Arc<FabricMetadata>,
    pub(crate) quilt: Arc<QuiltMetadata>,
    pub(crate) forge: Arc<ForgeMetadata>,
    pub(crate) neoforge: Arc<NeoForgeMetadata>,
}

/// Operation ids attached to crate events.
#[derive(Debug, Default)]
pub(crate) struct OperationRegistry {
    installations: Mutex<HashMap<String, OperationId>>,
    pending_installs: Mutex<HashMap<String, OperationId>>,
    downloads: Mutex<HashMap<String, OperationId>>,
    processes: Mutex<HashMap<String, OperationId>>,
    pending_processes: Mutex<HashMap<String, OperationId>>,
    runtime: Mutex<Option<OperationId>>,
}

impl OperationRegistry {
    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Remember the operation that is about to install into an instance.
    pub(crate) fn begin_install(&self, instance: &InstanceId, operation: OperationId) {
        Self::lock(&self.pending_installs).insert(instance.to_string(), operation);
    }

    /// Bind a known attempt to its operation.
    pub(crate) fn bind_installation(&self, installation: &str, operation: OperationId) {
        Self::lock(&self.installations).insert(installation.to_owned(), operation);
    }

    /// Remove the pending marker for an instance.
    pub(crate) fn finish_pending_install(&self, instance: &InstanceId) {
        Self::lock(&self.pending_installs).remove(instance.as_str());
    }

    /// Operation for an install event.
    pub(crate) fn installation_event(&self, event: &InstallEvent) -> OperationId {
        let id = event.installation_id();
        if let Some(operation) = Self::lock(&self.installations).get(id).copied() {
            return operation;
        }
        if let InstallEvent::Started { instance_id, .. } = event
            && let Some(operation) = Self::lock(&self.pending_installs)
                .get(instance_id.as_str())
                .copied()
        {
            Self::lock(&self.installations).insert(id.to_owned(), operation);
            return operation;
        }
        let operation = OperationId::new();
        Self::lock(&self.installations).insert(id.to_owned(), operation);
        operation
    }

    /// Bind a download task before it is enqueued.
    pub(crate) fn bind_download(&self, task: &str, operation: OperationId) {
        Self::lock(&self.downloads).insert(task.to_owned(), operation);
    }

    /// Operation for a download event, allocated lazily for recovered tasks.
    pub(crate) fn download(&self, task: &str) -> OperationId {
        if let Some(operation) = Self::lock(&self.downloads).get(task).copied() {
            return operation;
        }
        let operation = OperationId::new();
        Self::lock(&self.downloads).insert(task.to_owned(), operation);
        operation
    }

    /// Bind a process before spawning it.
    pub(crate) fn begin_process(&self, instance: &InstanceId, operation: OperationId) {
        Self::lock(&self.pending_processes).insert(instance.to_string(), operation);
    }

    /// Bind the returned process id to the pending operation.
    pub(crate) fn bind_process(&self, instance: &InstanceId, process: &str) -> OperationId {
        let operation = Self::lock(&self.pending_processes)
            .remove(instance.as_str())
            .unwrap_or_default();
        Self::lock(&self.processes).insert(process.to_owned(), operation);
        operation
    }

    /// Finish a pending process marker after a failed spawn.
    pub(crate) fn finish_pending_process(&self, instance: &InstanceId) {
        Self::lock(&self.pending_processes).remove(instance.as_str());
    }

    /// Operation for a process event.
    pub(crate) fn process(&self, instance: &str, process: &str) -> OperationId {
        if let Some(operation) = Self::lock(&self.processes).get(process).copied() {
            return operation;
        }
        let operation = Self::lock(&self.pending_processes).remove(instance);
        let operation = operation.unwrap_or_default();
        Self::lock(&self.processes).insert(process.to_owned(), operation);
        operation
    }

    /// Set the operation used for the current runtime command.
    pub(crate) fn set_runtime(&self, operation: OperationId) {
        *Self::lock(&self.runtime) = Some(operation);
    }

    /// Clear the runtime operation.
    pub(crate) fn clear_runtime(&self) {
        *Self::lock(&self.runtime) = None;
    }

    /// Operation for a runtime event.
    pub(crate) fn runtime(&self) -> OperationId {
        let mut slot = Self::lock(&self.runtime);
        *slot.get_or_insert_with(OperationId::new)
    }
}

pub(crate) struct LauncherInner {
    pub(crate) config: LauncherConfig,
    pub(crate) data_root: PathBuf,
    pub(crate) db: Database,
    pub(crate) storage: LocalStorage,
    pub(crate) downloads: DownloadManager,
    pub(crate) metadata: MetadataClients,
    pub(crate) resolver: DependencyResolver,
    pub(crate) instances: InstanceManager,
    pub(crate) install: Arc<InstallEngine>,
    pub(crate) runtimes: RuntimeManager,
    pub(crate) backups: BackupManager,
    pub(crate) integrity: IntegrityService,
    pub(crate) metrics: MetricsRegistry,
    pub(crate) auth: AuthManager,
    pub(crate) processes: ProcessManager,
    pub(crate) launch_events: BroadcastLaunchEvents,
    pub(crate) modpack: crate::modpack::ModpackServices,
    pub(crate) events: broadcast::Sender<LauncherEvent>,
    pub(crate) operations: OperationRegistry,
    /// Persisted network policy; the live scheduler reads `downloads.limits()`.
    pub(crate) network: Mutex<crate::config::NetworkConfig>,
    pub(crate) install_cancellations: Mutex<HashMap<String, CancelToken>>,
    pub(crate) runtime_lock: tokio::sync::Mutex<()>,
    pub(crate) tasks: Mutex<Vec<JoinHandle<()>>>,
    pub(crate) logging: Mutex<Option<LoggingGuard>>,
    pub(crate) shutdown: AtomicBool,
    pub(crate) startup: Mutex<StartupReport>,
}

/// Stable facade over every launcher service.
#[derive(Clone)]
pub struct Launcher {
    pub(crate) inner: Arc<LauncherInner>,
}

impl Launcher {
    /// Open every service, run migrations and recover interrupted work.
    pub async fn open(config: LauncherConfig) -> Result<Self, ApiError> {
        config.validate()?;
        let data_root = config.resolved_data_root()?;
        std::fs::create_dir_all(&data_root).map_err(|error| {
            ApiError::new(
                ApiErrorCode::ConfigIo,
                format!("create data root {}: {error}", data_root.display()),
            )
        })?;

        let logging = init_logging(&config, &data_root)?;

        // storage.json is the user-facing source of truth. Only write it when the
        // caller supplied a set or there is no file yet; opening with defaults must
        // never wipe a user's custom roots.
        if let Some(storage_config) = &config.storage {
            storage_config.save(&data_root)?;
        } else if !StorageConfig::path(&data_root).exists() {
            StorageConfig::default_layout(&data_root)?.save(&data_root)?;
        }

        let db = Database::open(data_root.join("launcher.db"))?;
        let storage = LocalStorage::open(&data_root, db.clone()).await?;
        let metrics = MetricsRegistry::default();

        let downloads = open_downloads(&config, &db, &storage).await?;

        let http = metadata_http(&config);
        let mojang = Arc::new(MojangMetadata::new(
            db.clone(),
            MojangConfig {
                manifest_url: config.services.mojang_manifest_url.clone(),
                cache_ttl: Duration::from_secs(300),
                offline: config.network.offline,
                http: http.clone(),
            },
        )?);
        let fabric = Arc::new(FabricMetadata::new(
            db.clone(),
            FabricConfig {
                base_url: config.services.fabric_base_url.clone(),
                cache_ttl: Duration::from_secs(1800),
                offline: config.network.offline,
                http: http.clone(),
            },
        )?);
        let quilt = Arc::new(QuiltMetadata::new(
            db.clone(),
            QuiltConfig {
                base_url: config.services.quilt_base_url.clone(),
                cache_ttl: Duration::ZERO,
                offline: config.network.offline,
                http: http.clone(),
            },
        )?);
        let forge = Arc::new(ForgeMetadata::new(
            db.clone(),
            ForgeConfig {
                maven_url: config.services.forge_maven_url.clone(),
                promotions_url: config.services.forge_promotions_url.clone(),
                cache_ttl: Duration::from_secs(3600),
                offline: config.network.offline,
                http: http.clone(),
            },
        )?);
        let neoforge = Arc::new(NeoForgeMetadata::new(
            db.clone(),
            NeoForgeConfig {
                maven_url: config.services.neoforge_maven_url.clone(),
                cache_ttl: Duration::from_secs(3600),
                offline: config.network.offline,
                http,
            },
        )?);

        let domain_sink = Arc::new(BroadcastEventSink::new(EVENT_BUFFER));
        let instances = InstanceManager::new(db.clone(), data_root.clone())
            .with_events(domain_sink.clone() as Arc<dyn EventSink>);

        let registry = LoaderRegistry::default()
            .with_fabric(Arc::clone(&fabric))
            .with_quilt(Arc::clone(&quilt))
            .with_forge(
                Arc::clone(&forge),
                Arc::new(downloads.clone()),
                storage.clone(),
            )
            .with_neoforge(
                Arc::clone(&neoforge),
                Arc::new(downloads.clone()),
                storage.clone(),
            );

        let install = Arc::new({
            let engine = InstallEngine::new(
                storage.clone(),
                downloads.clone(),
                Arc::clone(&mojang) as Arc<dyn launcher_metadata::MetadataSource>,
                instances.clone(),
                registry,
            )
            .with_events(domain_sink.clone() as Arc<dyn EventSink>);
            match &config.services.asset_resources_base {
                Some(base) => engine.with_resources_base(base.clone()),
                None => engine,
            }
        });

        let runtime_config = RuntimeManagerConfig {
            mojang_index_url: config.services.mojang_java_index_url.clone(),
            adoptium_base_url: config.services.adoptium_base_url.clone(),
            http: runtime_http(&config),
            event_buffer: EVENT_BUFFER,
            cache_root: Some(data_root.join("cache")),
        };
        let runtime_storage: Arc<dyn StorageManager> = Arc::new(storage.clone());
        let runtimes = RuntimeManager::open(
            runtime_storage,
            db.clone(),
            downloads.clone(),
            runtime_config,
        )
        .await?;

        let backups =
            BackupManager::for_storage(&storage, db.clone(), env!("CARGO_PKG_VERSION")).await?;
        let integrity =
            IntegrityService::new(storage.clone(), downloads.clone()).with_metrics(metrics.clone());

        let auth = open_auth(&config, &data_root).await?;

        let launch_events = BroadcastLaunchEvents::new(EVENT_BUFFER);
        let launch_sink: Arc<dyn LaunchEventSink> = Arc::new(launch_events.clone());
        let processes = ProcessManager::with_config(
            launch_sink,
            ProcessManagerConfig {
                output_lines: 4_000,
                grace: Duration::from_secs(10),
            },
        )?;

        let modpack = crate::modpack::ModpackServices::open(
            &config,
            &data_root,
            &storage,
            &downloads,
            &instances,
            Arc::clone(&install),
        )?;

        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let startup = StartupReport::empty(data_root.clone());

        let inner = Arc::new(LauncherInner {
            config: config.clone(),
            data_root: data_root.clone(),
            db,
            storage,
            downloads,
            metadata: MetadataClients {
                mojang,
                fabric,
                quilt,
                forge,
                neoforge,
            },
            resolver: DependencyResolver::new(),
            instances,
            install,
            runtimes,
            backups,
            integrity,
            metrics,
            auth,
            processes,
            launch_events,
            modpack,
            events,
            operations: OperationRegistry::default(),
            network: Mutex::new(config.network.clone()),
            install_cancellations: Mutex::new(HashMap::new()),
            runtime_lock: tokio::sync::Mutex::new(()),
            tasks: Mutex::new(Vec::new()),
            logging: Mutex::new(logging),
            shutdown: AtomicBool::new(false),
            startup: Mutex::new(startup),
        });

        // The metrics bridge consumes the same domain events without taking them from
        // the UI: broadcast channels fan out.
        let bridge = EventMetricsBridge::new(inner.metrics.clone());
        let bridge_task = bridge.spawn(domain_sink.subscribe());
        push_task(Arc::clone(&inner), bridge_task);

        let launcher = Self { inner };
        launcher.start_event_pumps(&domain_sink);
        launcher.run_startup_recovery().await;
        Ok(launcher)
    }

    /// Effective configuration (resolved data root stays as written).
    ///
    /// This is the snapshot captured by [`Launcher::open`]. Editing `launcher.json`
    /// while the launcher runs does not change a live process: `client_id`,
    /// `network.offline`, the service endpoints, Java policy and logging are consumed
    /// once during construction, and the download/metadata clients keep the values
    /// they were built with.
    ///
    /// Network changes with a live sink go through
    /// [`Launcher::update_network_settings`]: concurrency and the per-host request
    /// rate apply immediately, while proxy, timeouts, redirects and offline mode are
    /// saved for the next start. Storage roots and download limits also have their
    /// own commands.
    pub fn config(&self) -> &LauncherConfig {
        &self.inner.config
    }

    /// Absolute data root.
    pub fn data_root(&self) -> &Path {
        &self.inner.data_root
    }

    /// Database handle.
    pub fn database(&self) -> &Database {
        &self.inner.db
    }

    /// Storage handle.
    pub fn storage(&self) -> &LocalStorage {
        &self.inner.storage
    }

    /// What recovery did when the launcher opened.
    pub fn startup_report(&self) -> StartupReport {
        self.inner
            .startup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Subscribe to the facade event stream.
    pub fn subscribe(&self) -> broadcast::Receiver<LauncherEvent> {
        self.inner.events.subscribe()
    }

    /// Publish one event. A channel with no subscribers is normal.
    pub(crate) fn emit(&self, event: LauncherEvent) {
        let _ = self.inner.events.send(event);
    }

    /// Publish a typed failure for a background operation.
    pub(crate) fn emit_error(&self, operation: OperationId, error: &ApiError) {
        self.emit(LauncherEvent::Error {
            operation,
            error: error.summary(),
        });
    }

    /// Gracefully stop processes and the download dispatcher, then drain the pumps.
    pub async fn shutdown(&self) -> Result<(), ApiError> {
        if self.inner.shutdown.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        {
            let tokens = self
                .inner
                .install_cancellations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for token in tokens.values() {
                token.cancel();
            }
        }
        self.inner.downloads.shutdown();
        self.inner.processes.shutdown().await;

        let handles: Vec<JoinHandle<()>> = {
            let mut tasks = self
                .inner
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *tasks)
        };
        for handle in handles {
            handle.abort();
        }
        self.inner
            .logging
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        Ok(())
    }

    fn start_event_pumps(&self, domain_sink: &Arc<BroadcastEventSink>) {
        let inner = Arc::clone(&self.inner);
        let mut domain_rx = domain_sink.subscribe();
        push_task(
            Arc::clone(&inner),
            tokio::spawn(async move {
                loop {
                    match domain_rx.recv().await {
                        Ok(event) => {
                            let operation = domain_operation(&event);
                            let event = crate::events::sanitize_domain_event(event);
                            let _ = inner
                                .events
                                .send(LauncherEvent::Domain { operation, event });
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }),
        );

        let inner = Arc::clone(&self.inner);
        let mut install_rx = self.inner.install.subscribe();
        push_task(
            Arc::clone(&inner),
            tokio::spawn(async move {
                let mut throttle = ProgressThrottle::new();
                loop {
                    match install_rx.recv().await {
                        Ok(event) => {
                            if let InstallEvent::StepProgress {
                                installation_id,
                                ordinal,
                                progress,
                                ..
                            } = &event
                            {
                                let key = format!("{installation_id}:{ordinal}");
                                let fraction = if progress.total > 0 {
                                    progress.done as f64 / progress.total as f64
                                } else {
                                    0.0
                                };
                                if !throttle.should_emit(&key, fraction) {
                                    continue;
                                }
                            }
                            let operation = inner.operations.installation_event(&event);
                            let event = crate::events::sanitize_install_event(event);
                            let _ = inner
                                .events
                                .send(LauncherEvent::Installation { operation, event });
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }),
        );

        let inner = Arc::clone(&self.inner);
        let mut download_rx = self.inner.downloads.subscribe();
        push_task(
            Arc::clone(&inner),
            tokio::spawn(async move {
                let mut throttle = ProgressThrottle::new();
                loop {
                    match download_rx.recv().await {
                        Ok(event) => {
                            let view = DownloadEventView::from_event(&event);
                            if let Some((key, fraction)) = view.progress_key()
                                && !throttle.should_emit(key, fraction)
                            {
                                continue;
                            }
                            let operation = inner.operations.download(event.id());
                            let _ = inner.events.send(LauncherEvent::Download {
                                operation,
                                event: view,
                            });
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }),
        );

        let inner = Arc::clone(&self.inner);
        let mut launch_rx = self.inner.launch_events.subscribe();
        push_task(
            Arc::clone(&inner),
            tokio::spawn(async move {
                loop {
                    match launch_rx.recv().await {
                        Ok(event) => {
                            let view = ProcessEventView::from_event(&event);
                            let (instance, process) = match &event {
                                LaunchEvent::ProcessStarted {
                                    instance,
                                    process_id,
                                    ..
                                } => (instance.to_string(), process_id.to_string()),
                                LaunchEvent::Output { process_id, .. }
                                | LaunchEvent::ProcessExited { process_id, .. }
                                | LaunchEvent::NativesCleaned { process_id, .. } => {
                                    let instance = inner
                                        .processes
                                        .record(*process_id)
                                        .map(|record| record.instance.to_string())
                                        .unwrap_or_default();
                                    (instance, process_id.to_string())
                                }
                            };
                            let operation = inner.operations.process(&instance, &process);
                            let _ = inner.events.send(LauncherEvent::Process {
                                operation,
                                event: view,
                            });
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }),
        );

        let inner = Arc::clone(&self.inner);
        let mut runtime_rx = self.inner.runtimes.subscribe();
        push_task(
            Arc::clone(&inner),
            tokio::spawn(async move {
                let mut throttle = ProgressThrottle::new();
                loop {
                    match runtime_rx.recv().await {
                        Ok(event) => {
                            let view = RuntimeEventView::from_event(&event);
                            if let Some((key, fraction)) = view.progress_key()
                                && !throttle.should_emit(&key, fraction)
                            {
                                continue;
                            }
                            let operation = inner.operations.runtime();
                            let _ = inner.events.send(LauncherEvent::Runtime {
                                operation,
                                event: view,
                            });
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }),
        );
    }

    async fn run_startup_recovery(&self) {
        let mut report = StartupReport::empty(self.inner.data_root.clone());

        match self.inner.downloads.recover().await {
            Ok(recovery) => {
                report.downloads = DownloadRecoverySummary {
                    completed: recovery.completed,
                    dropped: recovery.dropped,
                    truncated: recovery.truncated,
                    requeued: recovery.requeued,
                };
            }
            Err(error) => report.warnings.push(format!("download recovery: {error}")),
        }
        if let Err(error) = self.inner.downloads.start() {
            report
                .warnings
                .push(format!("download dispatcher: {error}"));
        }

        let transactions = TransactionManager::new(self.inner.db.clone());
        match transactions.recover_all(&self.inner.data_root).await {
            Ok(reports) => {
                report.transactions = reports
                    .into_iter()
                    .map(|entry| TransactionRecoverySummary {
                        root: entry.root,
                        entries: entry.entries.len(),
                    })
                    .collect();
            }
            Err(error) => report
                .warnings
                .push(format!("transaction recovery: {error}")),
        }

        match self.inner.install.recover().await {
            Ok(entries) => {
                report.installations = entries
                    .into_iter()
                    .map(|entry| InstallationRecoveryEntry {
                        installation_id: entry.installation_id,
                        instance_id: entry.instance_id.to_string(),
                        action: entry.action.as_str().to_owned(),
                        generation: entry.generation,
                        rolled_back: entry.rolled_back,
                    })
                    .collect();
            }
            Err(error) => report
                .warnings
                .push(format!("installation recovery: {error}")),
        }

        match GarbageCollector::new(&self.inner.data_root, self.inner.db.clone()) {
            Ok(collector) => match collector.recover_interrupted(60).await {
                Ok(count) => report.gc_jobs_recovered = count,
                Err(error) => report
                    .warnings
                    .push(format!("garbage collector recovery: {error}")),
            },
            Err(error) => report.warnings.push(format!("garbage collector: {error}")),
        }

        report.stale_locks_removed = self.reap_stale_locks();

        if self.inner.config.java.discover_on_startup {
            match self.inner.runtimes.discover().await {
                Ok(discovery) => {
                    if !discovery.warnings.is_empty() {
                        report.warnings.push(format!(
                            "java discovery reported {} warning(s)",
                            discovery.warnings.len()
                        ));
                    }
                }
                Err(error) => report.warnings.push(format!("java discovery: {error}")),
            }
        }

        let operation = OperationId::new();
        for warning in &report.warnings {
            let _ = self.inner.events.send(LauncherEvent::Diagnostics {
                operation,
                level: DiagnosticLevel::Warning,
                message: warning.clone(),
            });
        }
        *self
            .inner
            .startup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = report;
    }

    fn reap_stale_locks(&self) -> usize {
        let mut removed = 0;
        for root in self.inner.storage.roots() {
            if root.category != StorageCategory::Instances {
                continue;
            }
            let lock_dir = root.path.join(".locks");
            let Ok(entries) = std::fs::read_dir(&lock_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) != Some("lock") {
                    continue;
                }
                match FileLock::try_acquire_exclusive(&path) {
                    Ok(Some(guard)) => {
                        drop(guard);
                        if launcher_utils::remove_file_retry(&path).is_ok() {
                            removed += 1;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "could not probe a lock file");
                    }
                }
            }
        }
        removed
    }
}

pub(crate) fn push_task(inner: Arc<LauncherInner>, handle: JoinHandle<()>) {
    inner
        .tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(handle);
}

fn init_logging(
    config: &LauncherConfig,
    data_root: &Path,
) -> Result<Option<LoggingGuard>, ApiError> {
    let mut logging = logging::launcher_logging_config(data_root, config.log_filter.clone())?;
    logging.console = false;
    if !config.file_logging {
        logging.file = None;
    }
    Ok(Some(logging::init(logging)?))
}

async fn open_downloads(
    config: &LauncherConfig,
    db: &Database,
    storage: &LocalStorage,
) -> Result<DownloadManager, ApiError> {
    let manager_config = DownloadManagerConfig {
        global_concurrency: config.network.concurrency.global,
        per_host_concurrency: config.network.concurrency.per_host,
        requests_per_second: config
            .network
            .concurrency
            .requests_per_second
            .and_then(NonZeroU32::new),
        retry: RetryPolicy::default(),
        reserve_bytes: 64 * 1024 * 1024,
        max_pending: 10_000,
        progress_interval: crate::events::MIN_PROGRESS_INTERVAL,
        link_policy: launcher_storage::LinkPolicy::Auto,
        max_body_bytes: launcher_download::http::DEFAULT_MAX_BODY_BYTES,
        event_buffer: EVENT_BUFFER,
    };
    let http = DownloadHttpConfig {
        user_agent: config.user_agent.clone(),
        connect_timeout: Duration::from_millis(config.network.connect_timeout_ms),
        read_timeout: Duration::from_millis(config.network.request_timeout_ms),
        max_redirects: config.network.max_redirects,
        max_body_bytes: launcher_download::http::DEFAULT_MAX_BODY_BYTES,
        proxy: config.network.proxy.clone(),
    };
    let transport: Arc<dyn Transport> = Arc::new(HttpTransport::new(http)?);
    let cas: CasStore = storage.cas().clone();
    // The constructor already runs recovery; `Launcher::run_startup_recovery`
    // calls `recover()` once more to capture the counters for the typed report.
    Ok(DownloadManager::open_with(manager_config, db.clone(), transport, Some(cas)).await?)
}

fn metadata_http(config: &LauncherConfig) -> MetadataHttpConfig {
    MetadataHttpConfig {
        user_agent: config.user_agent.clone(),
        connect_timeout: Duration::from_millis(config.network.connect_timeout_ms),
        request_timeout: Duration::from_millis(config.network.request_timeout_ms),
        max_redirects: config.network.max_redirects,
        max_body_bytes: 64 * 1024 * 1024,
        retry: RetryConfig::default(),
        proxy: config.network.proxy.clone(),
    }
}

fn runtime_http(config: &LauncherConfig) -> HttpSettings {
    HttpSettings {
        user_agent: config.user_agent.clone(),
        connect_timeout: Duration::from_millis(config.network.connect_timeout_ms),
        request_timeout: Duration::from_millis(config.network.request_timeout_ms),
        max_body_bytes: 16 * 1024 * 1024,
        max_redirects: config.network.max_redirects,
        proxy: config.network.proxy.clone(),
    }
}

async fn open_auth(config: &LauncherConfig, data_root: &Path) -> Result<AuthManager, ApiError> {
    let path = data_root.join("auth").join("accounts.json");
    let secrets = Arc::new(KeyringSecretStore::new("ClyroLauncher"));
    let storage = Arc::new(JsonFileStorage::new(path, secrets));
    let mut builder = AuthManager::builder().storage(storage);
    if let Some(client_id) = &config.client_id {
        builder = builder.microsoft_client_id(client_id.clone());
    }
    Ok(builder.build().await?)
}

fn domain_operation(event: &DomainEvent) -> OperationId {
    match event {
        DomainEvent::InstanceCreated { context, .. }
        | DomainEvent::InstanceDeleted { context, .. }
        | DomainEvent::InstanceRenamed { context, .. }
        | DomainEvent::InstanceStateChanged { context, .. }
        | DomainEvent::InstallationStarted { context, .. }
        | DomainEvent::MetadataResolved { context, .. }
        | DomainEvent::DownloadStarted { context, .. }
        | DomainEvent::DownloadProgress { context, .. }
        | DomainEvent::DownloadCompleted { context, .. }
        | DomainEvent::InstallationStepStarted { context, .. }
        | DomainEvent::InstallationCompleted { context, .. }
        | DomainEvent::InstallationFailed { context, .. }
        | DomainEvent::RepairCompleted { context, .. }
        | DomainEvent::InstanceReady { context, .. }
        | DomainEvent::ProcessStarted { context, .. }
        | DomainEvent::ProcessExited { context, .. } => context.operation,
    }
}
