//! Test doubles for external boundaries only: a local HTTP origin, the provider
//! transport seam, the base-install engine and a remote repository. Our own
//! workflow, plan and state code always runs for real.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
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
    Artifact, ArtifactHashes, ArtifactId, ArtifactKind, ArtifactSource, EnvironmentMatrix,
    EnvironmentSupport, GameRef, LockStage, LockedPack, LockedRuntime, OverrideEntry, OverrideSet,
    PackId, PackLock, PackManifest, Side,
};
use pack_install::{BaseInstallOutcome, BaseInstaller, PackInstaller};
use pack_resolver::{
    ContentProvider, ProjectRef, ProviderError, ProviderFile, ProviderId, ProviderRegistry,
    SearchQuery, VersionQuery, VersionRef,
};
use pack_sync::OverrideScope;
use pack_workflow::remote::{PackRemote, RemoteSelector, ResolvedRemote};
use semver::Version;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Local HTTP origin with fixed routes and a request counter.
pub struct TestServer {
    base_url: String,
    requests: Arc<AtomicUsize>,
    routes: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl TestServer {
    /// Starts a loopback server on an ephemeral port.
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

    /// Serves `bytes` at `path`.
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

    /// Requests served so far.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// Provider transport double keyed by the file id the lock names.
pub struct FakeProvider {
    id: ProviderId,
    files: Arc<Mutex<HashMap<String, ProviderFile>>>,
}

impl FakeProvider {
    /// Builds a provider over a shared map.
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

/// Base install double: reports a ready generation without Minecraft metadata.
#[derive(Default)]
pub struct TestBase {
    calls: AtomicUsize,
}

impl TestBase {
    /// Calls seen.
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

/// One fully wired test launcher.
pub struct TestEnv {
    /// Keeps the temp dir alive.
    pub temp: TempDir,
    /// Data root.
    pub data: std::path::PathBuf,
    /// Database.
    pub db: Database,
    /// Storage.
    pub storage: LocalStorage,
    /// Instances.
    pub manager: InstanceManager,
    /// Downloads.
    pub downloads: DownloadManager,
    /// Providers.
    pub providers: ProviderRegistry,
    /// Installer.
    pub installer: PackInstaller,
    /// Base double.
    pub base: Arc<TestBase>,
    /// Provider file map.
    pub provider_files: Arc<Mutex<HashMap<String, ProviderFile>>>,
    /// HTTP origin.
    pub server: TestServer,
}

impl TestEnv {
    /// Builds everything for one test.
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
        let provider_files: Arc<Mutex<HashMap<String, ProviderFile>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut providers = ProviderRegistry::new();
        providers
            .register(Arc::new(FakeProvider::new(
                "direct-http",
                Arc::clone(&provider_files),
            )))
            .expect("register direct");
        providers
            .register(Arc::new(FakeProvider::new(
                "modrinth",
                Arc::clone(&provider_files),
            )))
            .expect("register modrinth");
        let base = Arc::new(TestBase::default());
        let installer = PackInstaller::new(
            storage.clone(),
            downloads.clone(),
            InstanceManager::new(db.clone(), &data),
            providers.clone(),
            base.clone(),
        );
        let server = TestServer::start().await;
        Self {
            temp,
            data,
            db,
            storage,
            manager,
            downloads,
            providers,
            installer,
            base,
            provider_files,
            server,
        }
    }

    /// Staging root for imports.
    pub fn staging_root(&self) -> std::path::PathBuf {
        self.data.join("staging")
    }

    /// Registers a provider file under its source key.
    pub fn set_provider_file(&self, key: &str, file: ProviderFile) {
        self.provider_files
            .lock()
            .expect("files")
            .insert(key.to_owned(), file);
    }

    /// Creates a vanilla instance.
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
}

/// A manifest with no dependencies.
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

/// Builds a final lock from explicit artifacts and overrides.
pub fn lock(
    id: &str,
    version: &str,
    game: &str,
    mut artifacts: Vec<Artifact>,
    mut overrides: OverrideSet,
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
        stage: LockStage::Final,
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
pub fn embedded_artifact(id: &str, target: &str, bytes: &[u8]) -> Artifact {
    let hash = sha256(bytes);
    Artifact {
        id: ArtifactId::new(id).expect("artifact id"),
        kind: ArtifactKind::Mod,
        target: target.to_owned(),
        side: Side::Both,
        required: true,
        size: bytes.len() as u64,
        hashes: ArtifactHashes::from_sha256(hash.clone()),
        source: ArtifactSource::Embedded {
            path: format!("files/sha256/{hash}"),
        },
        metadata: None,
    }
}

/// Final artifact with a direct URL.
pub fn direct_artifact(id: &str, target: &str, url: &str, bytes: &[u8]) -> Artifact {
    let hash = sha256(bytes);
    Artifact {
        id: ArtifactId::new(id).expect("artifact id"),
        kind: ArtifactKind::Mod,
        target: target.to_owned(),
        side: Side::Both,
        required: true,
        size: bytes.len() as u64,
        hashes: ArtifactHashes::from_sha256(hash),
        source: ArtifactSource::Direct {
            url: url.to_owned(),
        },
        metadata: None,
    }
}

/// Bounded-side artifact used by optional-matrix tests.
pub fn client_artifact(id: &str, target: &str, bytes: &[u8]) -> Artifact {
    let mut artifact = embedded_artifact(id, target, bytes);
    artifact.side = Side::Optional(EnvironmentMatrix::new(
        EnvironmentSupport::Required,
        EnvironmentSupport::Unsupported,
    ));
    artifact
}

/// One override entry from bytes.
pub fn override_entry(path: &str, bytes: &[u8]) -> OverrideEntry {
    OverrideEntry {
        path: path.to_owned(),
        size: bytes.len() as u64,
        hashes: ArtifactHashes::from_sha256(sha256(bytes)),
    }
}

/// Writes a native pack directory.
pub fn write_native_pack(dir: &std::path::Path, manifest: &PackManifest, lock: &PackLock) {
    std::fs::create_dir_all(dir).expect("pack dir");
    std::fs::write(
        dir.join("pack.toml"),
        pack_core::io::serialize_manifest(manifest).expect("manifest toml"),
    )
    .expect("write manifest");
    std::fs::write(
        dir.join("pack.lock.json"),
        pack_core::io::serialize_lock(lock).expect("lock json"),
    )
    .expect("write lock");
}

/// Builds a ZIP from entries.
pub fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, DateTime, ZipWriter};
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(DateTime::default());
    for (name, bytes) in entries {
        writer.start_file(*name, options).expect("start entry");
        writer.write_all(bytes).expect("write entry");
    }
    writer.finish().expect("finish zip").into_inner()
}

/// SHA-256 hex.
pub fn sha256(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha256, Cursor::new(bytes)).expect("hash")
}

/// SHA-1 hex.
pub fn sha1(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha1, Cursor::new(bytes)).expect("hash")
}

/// SHA-512 hex.
pub fn sha512(bytes: &[u8]) -> String {
    hash_reader(HashAlgorithm::Sha512, Cursor::new(bytes)).expect("hash")
}

/// Provider file for bytes served by the local origin.
pub fn provider_file(provider: &str, filename: &str, url: String, bytes: &[u8]) -> ProviderFile {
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
            loaders: Vec::new(),
        },
        file_id: filename.to_owned(),
        filename: filename.to_owned(),
        size: bytes.len() as u64,
        hashes: ArtifactHashes::from_sha256(sha256(bytes)),
        distribution_allowed: true,
        url: Some(url),
        local_path: None,
        side: Side::Both,
    }
}

/// Remote repository double: immutable documents plus byte maps.
pub struct FakeRemote {
    release: ResolvedRemote,
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    overrides: Arc<Mutex<BTreeMap<(String, String), Vec<u8>>>>,
}

impl FakeRemote {
    /// Builds a remote over one release.
    pub fn new(release: ResolvedRemote) -> Self {
        Self {
            release,
            files: Arc::new(Mutex::new(BTreeMap::new())),
            overrides: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Registers embedded/pack file bytes.
    pub fn put_file(&self, path: &str, bytes: &[u8]) {
        self.files
            .lock()
            .expect("files")
            .insert(path.to_owned(), bytes.to_vec());
    }

    /// Registers override bytes.
    pub fn put_override(&self, scope: OverrideScope, path: &str, bytes: &[u8]) {
        self.overrides
            .lock()
            .expect("overrides")
            .insert((scope.as_str().to_owned(), path.to_owned()), bytes.to_vec());
    }

    /// Release this remote resolves to.
    pub fn release(&self) -> &ResolvedRemote {
        &self.release
    }
}

#[async_trait]
impl PackRemote for FakeRemote {
    async fn resolve(
        &self,
        _selector: &RemoteSelector,
    ) -> Result<ResolvedRemote, pack_workflow::WorkflowError> {
        Ok(self.release.clone())
    }

    async fn read_pack_file(
        &self,
        _release: &ResolvedRemote,
        path: &str,
    ) -> Result<Vec<u8>, pack_workflow::WorkflowError> {
        self.files
            .lock()
            .expect("files")
            .get(path)
            .cloned()
            .ok_or_else(|| pack_workflow::WorkflowError::MissingContent {
                path: path.to_owned(),
                detail: "fake remote has no such file".to_owned(),
            })
    }

    async fn read_override(
        &self,
        _release: &ResolvedRemote,
        scope: OverrideScope,
        path: &str,
    ) -> Result<Vec<u8>, pack_workflow::WorkflowError> {
        self.overrides
            .lock()
            .expect("overrides")
            .get(&(scope.as_str().to_owned(), path.to_owned()))
            .cloned()
            .ok_or_else(|| pack_workflow::WorkflowError::MissingContent {
                path: path.to_owned(),
                detail: "fake remote has no such override".to_owned(),
            })
    }
}
