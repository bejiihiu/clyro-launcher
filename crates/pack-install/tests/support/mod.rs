//! Test doubles for the external boundaries: a local HTTP origin, provider
//! transport (the `ContentProvider` seam) and the base-install engine. No real
//! network and no real Minecraft metadata are used.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use launcher_core::{
    CreateInstanceRequest, GameSpec, InstanceId, InstanceManager, LoaderSpec, MemorySpec,
    RuntimeSpec,
};
use launcher_db::Database;
use launcher_download::{DownloadManager, DownloadManagerConfig};
use launcher_install::CancelToken;
use launcher_storage::LocalStorage;
use launcher_utils::{HashAlgorithm, hash_reader};
use pack_core::{
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactSource, GameRef, LoaderType,
    LockStage, LockedPack, LockedRuntime, OverrideSet, PackId, PackLock, PackManifest, Side,
};
use pack_install::{
    BaseInstallOutcome, BaseInstaller, PackInstallRequest, PackInstaller, PackSources,
};
use pack_resolver::{
    ContentProvider, ProjectRef, ProviderError, ProviderFile, ProviderId, ProviderRegistry,
    SearchQuery, VersionQuery, VersionRef,
};
use semver::Version;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Local HTTP origin that serves fixed bytes and counts requests.
pub struct TestServer {
    base_url: String,
    requests: Arc<AtomicUsize>,
    routes: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl TestServer {
    /// Start a server on an ephemeral loopback port.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("addr");
        let requests = Arc::new(AtomicUsize::new(0));
        let routes: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let server_requests = Arc::clone(&requests);
        let server_routes = Arc::clone(&routes);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let requests = Arc::clone(&server_requests);
                let routes = Arc::clone(&server_routes);
                tokio::spawn(async move {
                    let mut buffer = [0u8; 8192];
                    let mut read = 0usize;
                    loop {
                        let Ok(count) = socket.read(&mut buffer[read..]).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        read += count;
                        if buffer[..read]
                            .windows(4)
                            .any(|window| window == b"\r\n\r\n")
                        {
                            break;
                        }
                        if read == buffer.len() {
                            return;
                        }
                    }
                    let head = String::from_utf8_lossy(&buffer[..read]);
                    let path = head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    requests.fetch_add(1, Ordering::SeqCst);
                    let body = routes.lock().expect("routes").get(path).cloned();
                    let response = match body {
                        Some(body) => {
                            let mut response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            response.extend_from_slice(&body);
                            response
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec(),
                    };
                    let _ = socket.write_all(&response).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
            routes,
        }
    }

    /// Serve `bytes` at `path`.
    pub fn put(&self, path: &str, bytes: impl Into<Vec<u8>>) {
        self.routes
            .lock()
            .expect("routes")
            .insert(path.to_owned(), bytes.into());
    }

    /// Full URL for `path`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Number of requests seen, including 404s.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// Provider transport double: returns the `ProviderFile` registered for a source
/// key and never touches the network itself.
pub struct FakeProvider {
    id: ProviderId,
    files: Arc<Mutex<HashMap<String, ProviderFile>>>,
}

impl FakeProvider {
    /// Build a provider over a shared file map.
    pub fn new(id: &str, files: Arc<Mutex<HashMap<String, ProviderFile>>>) -> Self {
        Self {
            id: ProviderId::new(id).expect("provider id"),
            files,
        }
    }
}

#[async_trait]
impl ContentProvider for FakeProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    async fn search(
        &self,
        _query: &SearchQuery,
    ) -> Result<Vec<pack_resolver::ProjectSummary>, ProviderError> {
        Err(unsupported(&self.id, "search"))
    }

    async fn project(
        &self,
        _project_id: &str,
    ) -> Result<pack_resolver::ProjectSummary, ProviderError> {
        Err(unsupported(&self.id, "project"))
    }

    async fn versions(
        &self,
        _query: &VersionQuery,
    ) -> Result<Vec<pack_resolver::VersionSummary>, ProviderError> {
        Err(unsupported(&self.id, "versions"))
    }

    async fn version_files(
        &self,
        _version_id: &str,
    ) -> Result<Vec<pack_resolver::ProviderFileRef>, ProviderError> {
        Err(unsupported(&self.id, "version_files"))
    }

    async fn resolve_file(&self, source: &ArtifactSource) -> Result<ProviderFile, ProviderError> {
        let key = source_key(source);
        self.files
            .lock()
            .expect("files")
            .get(&key)
            .cloned()
            .ok_or_else(|| ProviderError::NotFound {
                provider: self.id.to_string(),
                kind: "file",
                id: key,
            })
    }
}

fn unsupported(id: &ProviderId, capability: &'static str) -> ProviderError {
    ProviderError::Unsupported {
        provider: id.to_string(),
        capability,
    }
}

fn source_key(source: &ArtifactSource) -> String {
    match source {
        ArtifactSource::Modrinth { file_id, .. } => file_id.clone(),
        ArtifactSource::CurseForge { file_id, .. } => file_id.to_string(),
        ArtifactSource::Direct { url } => url.clone(),
        ArtifactSource::Git { path, .. } => path.clone(),
        ArtifactSource::ArtifactStore { object, .. } => object.clone(),
        ArtifactSource::Embedded { path } => path.clone(),
    }
}

/// Base-install double: records the call and reports a ready generation.
#[derive(Default)]
pub struct TestBase {
    calls: AtomicUsize,
}

impl TestBase {
    /// How many times the base installer was asked.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BaseInstaller for TestBase {
    async fn ensure_installed(
        &self,
        _manifest: &launcher_core::InstanceManifest,
        _runtime: &LockedRuntime,
        _options: &pack_install::PackInstallOptions,
        _cancel: &CancelToken,
    ) -> Result<BaseInstallOutcome, pack_install::PackInstallError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(BaseInstallOutcome {
            installed: true,
            resumed: false,
            generation: 1,
        })
    }
}

/// One test environment with a temp database, storage, downloader and installer.
pub struct TestEnv {
    #[allow(dead_code)]
    pub temp: TempDir,
    pub db: Database,
    pub storage: LocalStorage,
    pub manager: InstanceManager,
    pub installers: PackInstaller,
    pub provider_files: Arc<Mutex<HashMap<String, ProviderFile>>>,
    pub base: Arc<TestBase>,
    pub server: TestServer,
}

impl TestEnv {
    /// Build everything for one test.
    pub async fn new() -> Self {
        let temp = TempDir::new().expect("temp");
        let data = temp.path().join("data");
        let db = Database::open(temp.path().join("launcher.db")).expect("db");
        let storage = LocalStorage::open(&data, db.clone())
            .await
            .expect("storage");
        let downloads = DownloadManager::open(
            DownloadManagerConfig {
                global_concurrency: 2,
                per_host_concurrency: 2,
                ..DownloadManagerConfig::default()
            },
            db.clone(),
        )
        .await
        .expect("downloads");
        let manager = InstanceManager::new(db.clone(), &data);
        let installer_manager = InstanceManager::new(db.clone(), &data);

        let provider_files: Arc<Mutex<HashMap<String, ProviderFile>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut registry = ProviderRegistry::new();
        registry
            .register(Arc::new(FakeProvider::new(
                "modrinth",
                Arc::clone(&provider_files),
            )))
            .expect("register");
        registry
            .register(Arc::new(FakeProvider::new(
                "direct-http",
                Arc::clone(&provider_files),
            )))
            .expect("register");
        let base = Arc::new(TestBase::default());
        let installers = PackInstaller::new(
            storage.clone(),
            downloads.clone(),
            installer_manager,
            registry,
            base.clone(),
        );
        let server = TestServer::start().await;
        Self {
            temp,
            db,
            storage,
            manager,
            installers,
            provider_files,
            base,
            server,
        }
    }

    /// Register the provider file for a source key.
    pub fn set_provider_file(&self, key: &str, file: ProviderFile) {
        self.provider_files
            .lock()
            .expect("files")
            .insert(key.to_owned(), file);
    }

    /// Create a vanilla instance for `game`.
    pub async fn create_instance(&self, id: &InstanceId, game: &str) {
        let request = CreateInstanceRequest {
            id: id.clone(),
            name: "Test".to_owned(),
            game: GameSpec::release(game),
            loader: LoaderSpec::vanilla(),
            runtime: RuntimeSpec::default(),
            memory: MemorySpec::default(),
            game_directory: "game".to_owned(),
        };
        self.manager.create(request).await.expect("create instance");
    }

    /// Stage bytes into the CAS and return its SHA-256.
    pub async fn put_cas(&self, bytes: &[u8]) -> String {
        let record = self
            .storage
            .cas()
            .put_reader(None, Cursor::new(bytes.to_vec()))
            .await
            .expect("cas put");
        record.hash
    }
}

/// Build a manifest with no declared dependencies.
pub fn manifest(id: &str, version: &str, game: &str) -> PackManifest {
    pack_core::io::parse_manifest(&format!(
        r#"
schema_version = 1
id = "{id}"
name = "Test Pack"
version = "{version}"
[game]
id = "minecraft"
version = "{game}"
"#
    ))
    .expect("manifest")
    .manifest
}

/// Build a lock from explicit artifacts and overrides.
pub fn lock(
    id: &str,
    version: &str,
    game: &str,
    mut artifacts: Vec<Artifact>,
    mut overrides: OverrideSet,
    stage: LockStage,
) -> PackLock {
    artifacts.sort_by(|left, right| left.id.cmp(&right.id));
    overrides
        .common
        .sort_by(|left, right| left.path.cmp(&right.path));
    overrides
        .client
        .sort_by(|left, right| left.path.cmp(&right.path));
    overrides
        .server
        .sort_by(|left, right| left.path.cmp(&right.path));
    PackLock {
        schema_version: 1,
        stage,
        pack: LockedPack {
            id: PackId::new(id).expect("pack id"),
            version: Version::parse(version).expect("version"),
        },
        runtime: LockedRuntime {
            game: GameRef::minecraft(game),
            loader: None,
            java: None,
        },
        artifacts,
        overrides,
        release: None,
    }
}

/// Final artifact from bytes.
pub fn final_artifact(id: &str, target: &str, source: ArtifactSource, bytes: &[u8]) -> Artifact {
    Artifact {
        id: ArtifactId::new(id).expect("artifact id"),
        kind: ArtifactKind::Mod,
        target: target.to_owned(),
        side: Side::Both,
        required: true,
        size: bytes.len() as u64,
        hashes: ArtifactHashes::from_sha256(sha256(bytes)),
        source,
        metadata: None,
    }
}

/// Draft artifact from a provider key with only an external hash.
pub fn draft_artifact(id: &str, target: &str, source: ArtifactSource, bytes: &[u8]) -> Artifact {
    Artifact {
        id: ArtifactId::new(id).expect("artifact id"),
        kind: ArtifactKind::Mod,
        target: target.to_owned(),
        side: Side::Both,
        required: true,
        size: 0,
        hashes: ArtifactHashes {
            sha1: Some(sha1(bytes)),
            ..ArtifactHashes::default()
        },
        source,
        metadata: None,
    }
}

/// Provider file for remote bytes.
pub fn provider_file(
    provider: &str,
    filename: &str,
    url: String,
    bytes: &[u8],
    with_sha256: bool,
    distribution_allowed: bool,
) -> ProviderFile {
    let hashes = if with_sha256 {
        ArtifactHashes::from_sha256(sha256(bytes))
    } else {
        ArtifactHashes {
            sha1: Some(sha1(bytes)),
            ..ArtifactHashes::default()
        }
    };
    ProviderFile {
        provider: ProviderId::new(provider).expect("provider"),
        project: ProjectRef {
            project_id: filename.to_owned(),
            slug: None,
            title: filename.to_owned(),
            authors: Vec::new(),
            license: None,
            project_url: None,
        },
        version: VersionRef {
            version_id: "1".to_owned(),
            version_number: "1.0.0".to_owned(),
            channel: pack_core::ReleaseChannel::Stable,
            game_versions: vec!["1.21.1".to_owned()],
            loaders: Vec::<LoaderType>::new(),
        },
        file_id: filename.to_owned(),
        filename: filename.to_owned(),
        size: bytes.len() as u64,
        hashes,
        distribution_allowed,
        url: Some(url),
        local_path: None,
        side: Side::Both,
    }
}

/// Request helper.
pub fn request(
    instance_id: &InstanceId,
    manifest: PackManifest,
    lock: PackLock,
    sources: PackSources,
    options: pack_install::PackInstallOptions,
) -> PackInstallRequest {
    PackInstallRequest::new(instance_id.clone(), manifest, lock)
        .with_sources(sources)
        .with_options(options)
}

/// Hash helpers.
pub fn sha256(bytes: &[u8]) -> String {
    hash_bytes(HashAlgorithm::Sha256, bytes)
}

/// SHA-1 helper.
pub fn sha1(bytes: &[u8]) -> String {
    hash_bytes(HashAlgorithm::Sha1, bytes)
}

fn hash_bytes(algorithm: HashAlgorithm, bytes: &[u8]) -> String {
    hash_reader(algorithm, Cursor::new(bytes)).expect("hash")
}
