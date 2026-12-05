//! The real service graph used by the scenarios.
//!
//! This mirrors how `launcher-api` wires the launcher. Every component is the
//! production implementation; only the HTTP origin and the Java executable path are
//! fixtures. The facade-level scenario lives in `tests/facade_resources.rs`.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use launcher_core::{
    CreateInstanceRequest, GameChannel, InstanceId, InstanceManager, InstancePaths, InstanceState,
    LoaderId, LoaderSpec,
};
use launcher_db::Database;
use launcher_diagnostics::integrity::IntegrityService;
use launcher_download::{
    DownloadManager, DownloadManagerConfig, HttpConfig as DownloadHttpConfig, HttpTransport,
    Transport,
};
use launcher_install::{
    GameRef, InstallEngine, InstallOptions, InstallRequest, InstallSide, LoaderRegistry,
    LoaderRequest, RuntimePreference,
};
use launcher_metadata::{
    FabricConfig, FabricMetadata, HttpConfig as MetadataHttpConfig, MojangConfig, MojangMetadata,
};
use launcher_storage::{LinkPolicy, LocalStorage};
use launcher_utils::RetryPolicy;
use pack_install::PackInstaller;
use pack_resolver::ProviderRegistry;
use pack_workflow::{ImportWorkflow, UpdateWorkflow, registry::ImporterRegistry};
use provider_direct_http::{DirectHttpConfig, DirectHttpProvider};

use crate::fixture::FixtureServer;

/// User-Agent used by the test clients.
pub const USER_AGENT: &str = "ClyroLauncher-E2E/0.1";

/// Everything one scenario needs, built from real crates.
pub struct E2eEnv {
    /// Absolute data root shared by the DB, storage and cache.
    pub data_root: PathBuf,
    /// SQLite database.
    pub db: Database,
    /// Storage manager and CAS.
    pub storage: LocalStorage,
    /// Instance manager.
    pub instances: InstanceManager,
    /// Download manager.
    pub downloads: DownloadManager,
    /// Mojang metadata client pointed at the fixture origin.
    pub mojang: Arc<MojangMetadata>,
    /// Fabric metadata client pointed at the fixture origin.
    pub fabric: Arc<FabricMetadata>,
    /// Real installation engine with the fixture asset base.
    pub engine: Arc<InstallEngine>,
    /// Provider registry with the real direct-http provider.
    pub providers: ProviderRegistry,
    /// Pack installer over the real base-install engine.
    pub pack_installer: PackInstaller,
    /// Import/review/install workflow.
    pub import_workflow: ImportWorkflow,
    /// Update/apply/rollback workflow.
    pub update_workflow: UpdateWorkflow,
    /// Diagnostics repair service.
    pub integrity: IntegrityService,
    /// Staging root used by the import workflow.
    pub staging_root: PathBuf,
}

impl E2eEnv {
    /// Open the real graph over a data root, talking only to `server`.
    pub async fn open(data_root: &Path, server: &FixtureServer) -> Self {
        std::fs::create_dir_all(data_root).expect("data root");
        let data_root = std::path::absolute(data_root).expect("absolute data root");
        let db = Database::open(data_root.join("launcher.db")).expect("open database");
        let storage = LocalStorage::open(&data_root, db.clone())
            .await
            .expect("open storage");

        let http = DownloadHttpConfig {
            user_agent: USER_AGENT.to_owned(),
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(10),
            max_redirects: 5,
            ..DownloadHttpConfig::default()
        };
        let transport: Arc<dyn Transport> =
            Arc::new(HttpTransport::new(http).expect("download transport"));
        let downloads = DownloadManager::open_with(
            download_config(),
            db.clone(),
            transport,
            Some(storage.cas().clone()),
        )
        .await
        .expect("download manager");
        downloads.start().expect("start downloads");

        let metadata_http = MetadataHttpConfig {
            user_agent: USER_AGENT.to_owned(),
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(10),
            max_redirects: 5,
            max_body_bytes: 8 * 1024 * 1024,
            retry: launcher_metadata::RetryConfig::default(),
            proxy: None,
        };
        let mojang = Arc::new(
            MojangMetadata::new(
                db.clone(),
                MojangConfig {
                    manifest_url: format!("{}/version_manifest_v2.json", server.base_url()),
                    cache_ttl: Duration::from_secs(300),
                    offline: false,
                    http: metadata_http.clone(),
                },
            )
            .expect("mojang metadata"),
        );
        let fabric = Arc::new(
            FabricMetadata::new(
                db.clone(),
                FabricConfig {
                    base_url: server.base_url(),
                    cache_ttl: Duration::from_secs(300),
                    offline: false,
                    http: metadata_http,
                },
            )
            .expect("fabric metadata"),
        );

        let instances = InstanceManager::new(db.clone(), &data_root);
        let registry = LoaderRegistry::default().with_fabric(Arc::clone(&fabric));
        let engine = Arc::new(
            InstallEngine::new(
                storage.clone(),
                downloads.clone(),
                Arc::clone(&mojang) as Arc<dyn launcher_metadata::MetadataSource>,
                instances.clone(),
                registry,
            )
            .with_resources_base(server.base_url()),
        );

        let providers = provider_registry();
        let pack_installer = PackInstaller::with_engine(
            storage.clone(),
            downloads.clone(),
            instances.clone(),
            providers.clone(),
            Arc::clone(&engine),
        );
        let staging_root = data_root.join("cache").join("packs");
        let import_workflow = ImportWorkflow::new(
            ImporterRegistry::new(),
            pack_installer.clone(),
            instances.clone(),
            storage.clone(),
            staging_root.clone(),
        );
        let update_workflow = UpdateWorkflow::new(
            instances.clone(),
            downloads.clone(),
            providers.clone(),
            storage.clone(),
        );
        let integrity = IntegrityService::new(storage.clone(), downloads.clone());

        Self {
            data_root,
            db,
            storage,
            instances,
            downloads,
            mojang,
            fabric,
            engine,
            providers,
            pack_installer,
            import_workflow,
            update_workflow,
            integrity,
            staging_root,
        }
    }

    /// Close this handle and open the same data root again.
    ///
    /// The second open is what a launcher restart does: new SQLite connection, new
    /// download manager (which runs its recovery), new install engine.
    pub async fn reopen(self, server: &FixtureServer) -> Self {
        let data_root = self.data_root.clone();
        drop(self);
        // give the download dispatcher a moment to stop touching the DB
        tokio::time::sleep(Duration::from_millis(50)).await;
        Self::open(&data_root, server).await
    }

    /// Category directory under the default layout.
    pub fn category_root(&self, category: launcher_storage::StorageCategory) -> PathBuf {
        launcher_storage::StorageLayout::new(&self.data_root)
            .expect("storage layout")
            .category_path(category)
            .expect("category path")
    }

    /// Instance paths.
    pub fn paths(&self, instance: &InstanceId) -> InstancePaths {
        self.instances.paths(instance).expect("instance paths")
    }

    /// Create a vanilla instance.
    pub async fn create_vanilla_instance(&self, id: &str, game: &str) -> InstanceId {
        let id = InstanceId::parse(id).expect("instance id");
        self.instances
            .create(CreateInstanceRequest::new(id.clone(), "E2E Instance", game))
            .await
            .expect("create instance");
        id
    }

    /// Create an instance with a loader.
    pub async fn create_loader_instance(
        &self,
        id: &str,
        game: &str,
        loader: LoaderId,
        loader_version: &str,
    ) -> InstanceId {
        let id = InstanceId::parse(id).expect("instance id");
        let mut request = CreateInstanceRequest::new(id.clone(), "E2E Instance", game);
        request.loader = LoaderSpec::with_version(loader, loader_version);
        self.instances
            .create(request)
            .await
            .expect("create loader instance");
        id
    }

    /// A vanilla install request.
    pub fn vanilla_request(&self, instance: &InstanceId, game: &str) -> InstallRequest {
        InstallRequest {
            instance_id: instance.clone(),
            game: GameRef {
                version: game.to_owned(),
                channel: GameChannel::Release,
            },
            loader: None,
            side: InstallSide::Client,
            options: InstallOptions::default(),
            java: RuntimePreference::Auto,
        }
    }

    /// A loader install request.
    pub fn loader_request(
        &self,
        instance: &InstanceId,
        game: &str,
        loader: LoaderId,
        loader_version: &str,
    ) -> InstallRequest {
        InstallRequest {
            instance_id: instance.clone(),
            game: GameRef {
                version: game.to_owned(),
                channel: GameChannel::Release,
            },
            loader: Some(LoaderRequest {
                id: loader,
                version: loader_version.to_owned(),
            }),
            side: InstallSide::Client,
            options: InstallOptions::default(),
            java: RuntimePreference::Auto,
        }
    }

    /// Install a vanilla version and return the live generation.
    pub async fn install_vanilla(
        &self,
        instance: &InstanceId,
        game: &str,
    ) -> launcher_install::InstallOutcome {
        self.engine
            .install(self.vanilla_request(instance, game))
            .await
            .expect("vanilla install")
    }

    /// Latest installation row for an instance.
    pub async fn latest_installation(
        &self,
        instance: &InstanceId,
    ) -> launcher_db::InstallationRecord {
        self.db
            .installations()
            .latest_for_instance(instance.as_str())
            .await
            .expect("query installations")
            .expect("installation row")
    }

    /// Instance state from the manager.
    pub async fn state(&self, instance: &InstanceId) -> InstanceState {
        self.instances
            .status(instance)
            .await
            .expect("instance status")
            .state
    }
}

fn download_config() -> DownloadManagerConfig {
    DownloadManagerConfig {
        global_concurrency: 4,
        per_host_concurrency: 4,
        requests_per_second: NonZeroU32::new(2_000),
        retry: RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(40),
            jitter: false,
        },
        reserve_bytes: 0,
        max_pending: 1_000,
        progress_interval: Duration::from_millis(5),
        link_policy: LinkPolicy::Auto,
        event_buffer: 256,
        ..DownloadManagerConfig::default()
    }
}

fn provider_registry() -> ProviderRegistry {
    let mut providers = ProviderRegistry::new();
    let direct = DirectHttpProvider::new(DirectHttpConfig {
        trust: pack_security::TrustPolicy {
            allow_unknown_hosts: true,
            allow_loopback_http: true,
            ..pack_security::TrustPolicy::default()
        },
        ..DirectHttpConfig::default()
    })
    .expect("direct provider");
    providers
        .register(Arc::new(direct))
        .expect("register direct-http");
    providers
}
